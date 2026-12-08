//! The on-device chat UI bridge (feature `ui`): turns the companion's UI tap into a message
//! history, conversations, contact and channel lists and node status, and implements em-ui's
//! [`UiNode`] over them.
//!
//! Two sides share one [`UiBridge`] (normally the static [`UI_BRIDGE`]):
//!
//! - The mesh task calls [`UiBridge::exchange`] once per iteration (through
//!   [`MeshHooks::ui_exchange`](crate::MeshHooks::ui_exchange)). It drains the tap into the
//!   history, runs the commands the UI queued, expires unacknowledged sends, copies the tables
//!   again when they changed and refreshes the status at most once a second. It signals
//!   [`UiBridge::changed`] when anything moved.
//! - The UI task reads and commands through a [`UiHandle`] ([`UiBridge::handle`]).
//!
//! The state lives behind a critical-section mutex (the mesh task and the UI task may run on
//! different executors, and the radio's interrupt executor must not wait long), so every lock is
//! short and bounded:
//!
//! - nothing allocates or frees heap memory under the lock: the history, the conversation list
//!   and every read buffer are reserved beforehand, and new tables are built outside it and
//!   swapped in;
//! - the role is never called with it held;
//! - UI reads copy at most [`READ_BATCH`] items (or look at [`SCAN_CHUNK`] history slots) per
//!   lock and call the UI's closure outside it, so a closure may allocate, take its time, or call
//!   back into the handle.
//!
//! The history is allocated from the heap on the first exchange; if that fails the UI sees empty
//! lists and every send answers [`SendError::Busy`].
//!
//! Message text is private and never logged. The bridge keeps it in the history, whose slot is
//! wiped when the message is evicted. Copies already handed out are not wiped: the
//! `Message` and `ConvSummary` preview values a read returned, and whatever the UI keeps from
//! them (its cached rows, its draw buffers). History and unread counts live in RAM only and are lost on reboot; reading on the
//! device does not touch the phone's offline queue.

mod convert;
mod history;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;

use em_ui::model::{
    AdvertKind, Battery, BleInfo, ChannelKind, ChannelSummary, ContactKind, ContactSummary, ConvId,
    ConvKind, ConvSummary, Delivery, Heard, Message, MsgId, Name, NodeEvent, NodeStatus, PathInfo,
    RadioInfo, RadioState, Revisions, SendError, TEXT_MAX, UiNode,
};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use embermesh::role::{MeshEvent, Sys};
use embermesh::ui_tap::{
    NodeFacts, TapFrom, TapMsg, TapSink, UiCommand, UiRefusal, UiReply, UiRole,
};
use meshcore::chat::MAX_TEXT_LEN;
use meshcore::txt::{TXT_TYPE_PLAIN, TXT_TYPE_SIGNED_PLAIN};
use zeroize::Zeroize;

use crate::Cs;
use crate::signals::{MESH, MeshSignals};
use history::{History, NewEntry};

/// Messages the history keeps (all conversations together); the oldest goes first.
pub const HISTORY_CAP: usize = 1000;
/// UI commands waiting for the mesh task; more answer [`SendError::Busy`].
pub const PENDING_CAP: usize = 4;
/// Events waiting for the UI; when full the oldest is dropped.
pub const EVENTS_CAP: usize = 32;
/// Sends waiting for an ACK; when full the oldest is given up as failed.
pub const INFLIGHT_CAP: usize = 16;
/// The status is refreshed at most this often, ms.
pub const STATUS_PERIOD_MS: u32 = 1000;
/// Conversations kept; past it the oldest read one (else the oldest) is forgotten.
pub const CONVS_CAP: usize = 256;
/// Items a UI read copies per lock before calling its closure outside the lock.
pub const READ_BATCH: usize = 8;
/// History slots a paged read looks at per lock.
pub const SCAN_CHUNK: usize = 64;
/// Newest history entries checked for a peer's retry of a direct message already shown.
pub const DEDUP_SCAN: usize = 32;

/// What the platform knows that the role does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformFacts {
    /// Firmware version.
    pub firmware: &'static str,
    /// Build id.
    pub build: &'static str,
    /// Battery reading, when the board has one.
    pub battery: Option<Battery>,
    /// Bluetooth state. A `None` PIN is filled from the node's stored PIN when one is set.
    pub ble: BleInfo,
    /// The radio state; `None`: derived from the transmit gate (open: `Ok`, closed: `TxOff`).
    pub radio_state: Option<RadioState>,
}

/// A conversation: the history holds its messages, this its unread count and recency.
struct Conv {
    id: ConvId,
    unread: u16,
    last: MsgId,
    last_time: u32,
}

/// A contact as copied from the role's table.
struct CContact {
    prefix: [u8; 6],
    key8: [u8; 8],
    name: Name,
    kind: ContactKind,
    /// When we last heard it, by our clock (0: never).
    lastmod: u32,
    path: PathInfo,
}

/// A channel as copied from the role's table.
struct CChannel {
    idx: u8,
    name: Name,
    kind: ChannelKind,
}

/// A queued UI command. The text stays in the history entry `id`.
#[derive(Clone, Copy)]
enum Pending {
    Dm {
        id: MsgId,
        to: [u8; 6],
        attempt: u8,
        ts: Option<u32>,
    },
    Channel {
        id: MsgId,
        idx: u8,
    },
    Advert {
        flood: bool,
    },
}

/// Everything the bridge keeps (heap).
struct State {
    hist: History,
    /// Newest activity first.
    convs: Vec<Conv>,
    /// Last heard first.
    contacts: Vec<CContact>,
    /// By index.
    channels: Vec<CChannel>,
    /// The role's table counter at the last copy (`None`: never copied).
    tables_gen: Option<u32>,
    pending: heapless::Deque<Pending, PENDING_CAP>,
    /// Sends waiting for their ACK, with the deadline (ms).
    inflight: heapless::Vec<(MsgId, u32), INFLIGHT_CAP>,
    events: heapless::Deque<NodeEvent, EVENTS_CAP>,
    /// Moves each time an event is queued (the exchange signals on it).
    events_pushed: u32,
    revs: Revisions,
    /// The last status (`unread_total` is filled when read).
    status: Option<NodeStatus>,
    last_status_ms: Option<u32>,
    /// The wall clock at the last exchange (contact ages are counted from it).
    rtc_now: u32,
    /// Bytes of the node name as sent in front of a channel message.
    own_name_len: usize,
    /// The ms clock at the last exchange and the uptime counted so far (the ms clock wraps).
    last_ms: Option<u32>,
    uptime_ms: u64,
}

fn bump(r: &mut u32) {
    *r = r.wrapping_add(1);
}

impl State {
    fn try_new(cap: usize) -> Option<Self> {
        let hist = History::try_new(cap)?;
        let mut convs = Vec::new();
        convs.try_reserve_exact(CONVS_CAP).ok()?;
        Some(Self {
            hist,
            convs,
            contacts: Vec::new(),
            channels: Vec::new(),
            tables_gen: None,
            pending: heapless::Deque::new(),
            inflight: heapless::Vec::new(),
            events: heapless::Deque::new(),
            events_pushed: 0,
            revs: Revisions::default(),
            status: None,
            last_status_ms: None,
            rtc_now: 0,
            own_name_len: 0,
            last_ms: None,
            uptime_ms: 0,
        })
    }

    fn event(&mut self, ev: NodeEvent) {
        if self.events.is_full() {
            self.events.pop_front();
        }
        let _ = self.events.push_back(ev);
        bump(&mut self.events_pushed);
    }

    fn unread_total(&self) -> u16 {
        self.convs
            .iter()
            .fold(0u16, |a, c| a.saturating_add(c.unread))
    }

    fn contact(&self, p: &[u8; 6]) -> Option<&CContact> {
        self.contacts.iter().find(|c| &c.prefix == p)
    }

    fn channel(&self, idx: u8) -> Option<&CChannel> {
        self.channels.iter().find(|c| c.idx == idx)
    }

    /// Moves `conv` to the front with `last` as its newest message, counting it unread when
    /// it is incoming.
    fn touch(&mut self, conv: ConvId, last: MsgId, time: u32, incoming: bool) {
        let mut c = match self.convs.iter().position(|c| c.id == conv) {
            Some(i) => self.convs.remove(i),
            None => {
                if self.convs.len() >= CONVS_CAP
                    && let Some(i) = self
                        .convs
                        .iter()
                        .rposition(|c| c.unread == 0)
                        .or(self.convs.len().checked_sub(1))
                {
                    // Full: the oldest read conversation goes (else the oldest at all).
                    let gone = self.convs.remove(i);
                    if gone.unread != 0 {
                        bump(&mut self.revs.status);
                    }
                }
                Conv {
                    id: conv,
                    unread: 0,
                    last,
                    last_time: time,
                }
            }
        };
        c.last = last;
        c.last_time = time;
        if incoming {
            c.unread = c.unread.saturating_add(1);
            bump(&mut self.revs.status);
        }
        // The list's memory was reserved for CONVS_CAP up front: inserting never allocates here,
        // under the lock. (A list without room, which cannot happen, drops the entry.)
        if self.convs.len() < self.convs.capacity() {
            self.convs.insert(0, c);
        }
        bump(&mut self.revs.convs);
        bump(&mut self.revs.messages);
        if matches!(conv, ConvId::Channel(_)) {
            bump(&mut self.revs.channels);
        }
    }

    /// Adds a message to the history; forgets what referred to an evicted one.
    fn store(&mut self, n: NewEntry<'_>) -> MsgId {
        let (id, evicted) = self.hist.push(n);
        if let Some((old, conv)) = evicted {
            self.inflight.retain(|(i, _)| *i != old);
            self.pending.retain(|p| match p {
                Pending::Dm { id, .. } | Pending::Channel { id, .. } => *id != old,
                Pending::Advert { .. } => true,
            });
            // A read conversation whose newest message was evicted has none left: forget it.
            if let Some(i) = self.convs.iter().position(|c| c.id == conv)
                && self.convs[i].unread == 0
                && self.hist.get(self.convs[i].last).is_none()
            {
                self.convs.remove(i);
                bump(&mut self.revs.convs);
                if matches!(conv, ConvId::Channel(_)) {
                    bump(&mut self.revs.channels);
                }
            }
        }
        id
    }

    /// Moves a message to delivery state `d`. Acked is final: an ACK proves delivery, so a
    /// late timeout or a retry's reply never takes it back.
    fn set_delivery(&mut self, id: MsgId, d: Delivery) {
        if let Some(e) = self.hist.get_mut(id)
            && e.delivery != Some(d)
            && e.delivery != Some(Delivery::Acked)
        {
            e.delivery = Some(d);
            bump(&mut self.revs.messages);
            self.event(NodeEvent::Delivery { id, state: d });
        }
    }

    /// A received message from the tap.
    fn on_message(&mut self, m: &TapMsg<'_>) {
        if m.txt_type != TXT_TYPE_PLAIN && m.txt_type != TXT_TYPE_SIGNED_PLAIN {
            // CLI traffic is the app's business.
            return;
        }
        let (conv, sender, body) = match m.from {
            TapFrom::Contact(p) => {
                let sender = self.contact(&p).map(|c| c.name.clone()).unwrap_or_default();
                (ConvId::Dm(p), sender, convert::c_str(m.text))
            }
            TapFrom::Channel(i) => {
                let (n, t) = convert::split_channel_text(m.text);
                (ConvId::Channel(i), convert::name(n), t)
            }
        };
        let mut text: heapless::String<TEXT_MAX> = convert::lossy(body);
        // A peer that got no ACK sends the same message again (same timestamp and text, next
        // attempt), and each copy is delivered: show it once.
        if matches!(m.from, TapFrom::Contact(_))
            && self.hist.has_recent(conv, m.sender_ts, &text, DEDUP_SCAN)
        {
            text.zeroize();
            return;
        }
        let id = self.store(NewEntry {
            conv,
            outgoing: false,
            sender,
            time: m.sender_ts,
            text: &text,
            delivery: None,
            route: convert::route(m.path_len),
            snr_x4: Some(m.snr_x4),
        });
        text.zeroize();
        self.touch(conv, id, m.sender_ts, true);
        self.event(NodeEvent::NewMessage { conv, id });
    }

    /// A matched ACK from the tap.
    fn on_ack(&mut self, ack: u32) {
        let Some(e) = self.hist.find_ack(ack) else {
            return;
        };
        let id = e.id;
        self.inflight.retain(|(i, _)| *i != id);
        self.set_delivery(id, Delivery::Acked);
    }

    /// Queues a command; full is `Busy`.
    fn queue(&mut self, p: Pending) -> Result<(), SendError> {
        self.pending.push_back(p).map_err(|_| SendError::Busy)
    }

    /// Takes the next command and copies its text out (`len` bytes into `buf`).
    fn next_command(&mut self, buf: &mut [u8; MAX_TEXT_LEN]) -> Option<(Pending, usize)> {
        loop {
            let p = self.pending.pop_front()?;
            let id = match p {
                Pending::Dm { id, .. } | Pending::Channel { id, .. } => id,
                Pending::Advert { .. } => return Some((p, 0)),
            };
            // Gone from the history (evicted): nothing to send.
            let Some(e) = self.hist.get(id) else { continue };
            // A late ACK of the previous attempt arrived while the retry waited: it was
            // delivered, so the retry is not sent.
            if e.delivery == Some(Delivery::Acked) {
                continue;
            }
            let t = e.text().as_bytes();
            let n = t.len().min(MAX_TEXT_LEN);
            buf[..n].copy_from_slice(&t[..n]);
            return Some((p, n));
        }
    }

    /// Records what the role did with a command.
    fn apply(&mut self, p: Pending, r: UiReply, now: u32) {
        match (p, r) {
            (
                Pending::Dm { id, attempt, .. },
                UiReply::DmSent {
                    ts,
                    ack,
                    flood,
                    timeout_ms,
                },
            ) => {
                if self
                    .hist
                    .get(id)
                    .is_some_and(|e| e.delivery == Some(Delivery::Acked))
                {
                    return;
                }
                if let Some(e) = self.hist.get_mut(id) {
                    e.time = ts;
                    e.ts_known = true;
                    e.attempt = attempt;
                    e.sent_as_flood = flood;
                    if e.ack != 0 {
                        e.prev_ack = e.ack;
                    }
                    e.ack = ack;
                }
                self.inflight.retain(|(i, _)| *i != id);
                if self.inflight.is_full() {
                    let (old, _) = self.inflight.remove(0);
                    self.set_delivery(old, Delivery::Failed);
                }
                let _ = self.inflight.push((id, now.wrapping_add(timeout_ms)));
                self.set_delivery(id, Delivery::Sent);
            }
            (Pending::Channel { id, .. }, UiReply::ChannelSent { ts }) => {
                if let Some(e) = self.hist.get_mut(id) {
                    e.time = ts;
                    e.ts_known = true;
                }
                // A channel message ends at Sent: nobody acknowledges it.
                self.set_delivery(id, Delivery::Sent);
            }
            (Pending::Dm { id, .. } | Pending::Channel { id, .. }, _) => {
                self.set_delivery(id, Delivery::Failed);
            }
            (Pending::Advert { .. }, UiReply::AdvertSent) => {
                self.event(NodeEvent::AdvertDone(Ok(())));
            }
            (Pending::Advert { .. }, r) => {
                let e = match r {
                    UiReply::Refused(x) => refusal(x),
                    _ => SendError::Busy,
                };
                self.event(NodeEvent::AdvertDone(Err(e)));
            }
        }
    }

    /// Sends whose ACK did not come in time fail.
    fn expire(&mut self, now: u32) {
        let mut i = 0;
        while let Some(&(id, deadline)) = self.inflight.get(i) {
            if (now.wrapping_sub(deadline) as i32) >= 0 {
                self.inflight.remove(i);
                self.set_delivery(id, Delivery::Failed);
            } else {
                i += 1;
            }
        }
    }

    fn summary(&self, c: &Conv) -> ConvSummary {
        let (kind, name) = match c.id {
            ConvId::Dm(p) => match self.contact(&p) {
                Some(k) => (ConvKind::Dm(k.kind), k.name.clone()),
                None => (ConvKind::Dm(ContactKind::Unknown), convert::hex_name(&p)),
            },
            ConvId::Channel(i) => match self.channel(i) {
                Some(ch) => (ConvKind::Channel(ch.kind), ch.name.clone()),
                None => (ConvKind::Channel(ChannelKind::Private), channel_name(i)),
            },
        };
        let last = self.hist.get(c.last);
        ConvSummary {
            id: c.id,
            kind,
            name,
            last_time: c.last_time,
            preview: last.map(|e| convert::prefix(e.text())).unwrap_or_default(),
            preview_sender: last.map(|e| e.sender.clone()).unwrap_or_default(),
            preview_from_me: last.is_some_and(|e| e.outgoing),
            unread: c.unread,
        }
    }

    fn max_text(&self, conv: ConvId) -> usize {
        match conv {
            ConvId::Dm(_) => MAX_TEXT_LEN,
            ConvId::Channel(_) => MAX_TEXT_LEN.saturating_sub(self.own_name_len + 2),
        }
    }
}

/// "Channel N", for a channel the table does not hold (any more).
fn channel_name(i: u8) -> Name {
    let mut s = Name::new();
    let _ = core::fmt::Write::write_fmt(&mut s, format_args!("Channel {i}"));
    s
}

fn refusal(r: UiRefusal) -> SendError {
    match r {
        UiRefusal::NotFound => SendError::NotFound,
        UiRefusal::TableFull => SendError::TableFull,
        UiRefusal::TxOff => SendError::TxOff,
        UiRefusal::TooLong => SendError::TooLong,
        UiRefusal::NoPacket => SendError::Busy,
    }
}

/// The status a UI sees before the first exchange.
fn empty_status() -> NodeStatus {
    NodeStatus {
        name: Name::new(),
        pub_key: [0; 32],
        firmware: "",
        build: "",
        uptime_s: 0,
        clock: None,
        battery: None,
        radio: RadioInfo {
            state: RadioState::Starting,
            freq_khz: 0,
            bw_hz: 0,
            sf: 0,
            cr: 0,
            tx_dbm: 0,
            preset: None,
        },
        last_heard: None,
        ble: BleInfo {
            enabled: false,
            connected: false,
            bonded: None,
            pin: None,
        },
        contacts_known: 0,
        unread_total: 0,
    }
}

/// The status from the role's facts and the platform's.
fn build_status(
    nf: &NodeFacts,
    pf: &PlatformFacts,
    rtc_now: u32,
    tx_open: bool,
    uptime_s: u32,
) -> NodeStatus {
    let snap = &nf.snap;
    let last_heard = (snap.recent_count > 0).then(|| Heard {
        name: convert::name(&snap.recent[0].name),
        age_s: snap.recent[0].age_s,
        snr_x4: None,
    });
    let mut ble = pf.ble;
    if ble.pin.is_none() && nf.ble_pin != 0 {
        ble.pin = Some(nf.ble_pin);
    }
    let derived = if tx_open {
        RadioState::Ok
    } else {
        RadioState::TxOff
    };
    NodeStatus {
        name: convert::name(&nf.name),
        pub_key: nf.pub_key,
        firmware: pf.firmware,
        build: pf.build,
        uptime_s,
        clock: nf.clock_valid.then_some(rtc_now),
        battery: pf.battery,
        radio: RadioInfo {
            state: pf.radio_state.unwrap_or(derived),
            freq_khz: nf.freq_khz,
            bw_hz: nf.bw_hz,
            sf: nf.sf,
            cr: nf.cr,
            tx_dbm: nf.tx_dbm,
            preset: None,
        },
        last_heard,
        ble,
        contacts_known: nf.contacts,
        unread_total: 0,
    }
}

/// The bridge. See the module documentation.
pub struct UiBridge {
    state: Mutex<Cs, RefCell<Option<Box<State>>>>,
    changed: Signal<Cs, ()>,
    mesh: &'static MeshSignals,
    cap: usize,
    /// A failed history allocation was logged (it is retried on every exchange, logged once).
    alloc_warned: core::sync::atomic::AtomicBool,
}

impl core::fmt::Debug for UiBridge {
    // No message text in debug output.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UiBridge")
            .field("cap", &self.cap)
            .finish_non_exhaustive()
    }
}

/// The bridge the firmware uses (waking [`MESH`]).
pub static UI_BRIDGE: UiBridge = UiBridge::new(&MESH);

impl UiBridge {
    /// A bridge with no state yet that wakes `mesh` when the UI queues a command.
    pub const fn new(mesh: &'static MeshSignals) -> Self {
        Self::with_capacity(mesh, HISTORY_CAP)
    }

    /// [`new`](Self::new) with a history of `cap` messages.
    pub const fn with_capacity(mesh: &'static MeshSignals, cap: usize) -> Self {
        Self {
            state: Mutex::new(RefCell::new(None)),
            changed: Signal::new(),
            mesh,
            cap,
            alloc_warned: core::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Runs `f` on the state under the lock; `None` before the first exchange, after a failed
    /// allocation, or when called from inside another call's callback.
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> Option<R> {
        self.state.lock(|c| {
            let mut g = c.try_borrow_mut().ok()?;
            g.as_deref_mut().map(f)
        })
    }

    /// The UI's handle.
    pub fn handle(&'static self) -> UiHandle {
        UiHandle(self)
    }

    /// Waits until an exchange moved a revision or queued an event.
    pub async fn changed(&self) {
        self.changed.wait().await;
    }

    /// Once per mesh iteration, on the mesh task: allocates the state on the first call, copies
    /// the tables again when the role's table counter moved, drains the tap into the history,
    /// runs the queued commands (then wakes the mesh task so their packets go out), fails sends
    /// whose ACK is overdue and refreshes the status at most every [`STATUS_PERIOD_MS`].
    /// Signals [`changed`](Self::changed) when a revision moved or an event was queued.
    pub fn exchange(&self, role: &mut dyn UiRole, sys: &mut Sys<'_>, facts: &PlatformFacts) {
        let now = sys.env.ms.millis();
        let rtc = sys.env.rtc.now();
        let missing = self
            .state
            .lock(|c| c.try_borrow().is_ok_and(|g| g.is_none()));
        if missing {
            // Allocated outside the lock (a large block), then installed under it.
            let mut fresh = State::try_new(self.cap).map(Box::new);
            if fresh.is_none()
                && !self
                    .alloc_warned
                    .swap(true, core::sync::atomic::Ordering::Relaxed)
            {
                ::log::warn!("ui: no memory for the message history");
            }
            self.state.lock(|c| {
                if let Ok(mut g) = c.try_borrow_mut()
                    && g.is_none()
                {
                    *g = fresh.take();
                }
            });
            drop(fresh);
        }
        let start = self.state.lock(|c| {
            let Ok(mut g) = c.try_borrow_mut() else {
                return None;
            };
            g.as_deref_mut().map(|s| {
                if let Some(last) = s.last_ms {
                    s.uptime_ms += u64::from(now.wrapping_sub(last));
                }
                s.last_ms = Some(now);
                s.rtc_now = rtc;
                (s.revs, s.events_pushed, s.tables_gen)
            })
        });
        let Some((revs0, events0, gen0)) = start else {
            // No history: still empty the tap so no text waits in it.
            role.ui_drain(&mut Discard);
            return;
        };

        let table_gen = role.ui_tables_gen();
        if gen0 != Some(table_gen) {
            self.copy_tables(role, table_gen);
        }

        role.ui_drain(&mut Sink(self));

        let mut ran = false;
        let mut buf = [0u8; MAX_TEXT_LEN];
        while let Some((p, n)) = self.with(|s| s.next_command(&mut buf)).flatten() {
            let text = &buf[..n];
            let cmd = match p {
                Pending::Dm {
                    to, attempt, ts, ..
                } => UiCommand::SendDm {
                    to,
                    attempt,
                    ts,
                    text,
                },
                Pending::Channel { idx, .. } => UiCommand::SendChannel { idx, text },
                Pending::Advert { flood } => UiCommand::Advert { flood },
            };
            let r = role.ui_command(&cmd, sys);
            buf.zeroize();
            let now = sys.env.ms.millis();
            self.with(|s| s.apply(p, r, now));
            ran = true;
        }
        if ran {
            // The packets are queued in the role; its next step sends them.
            self.mesh.raise(MeshEvent::TIMER);
        }

        let due = self
            .with(|s| {
                s.expire(now);
                s.last_status_ms
                    .is_none_or(|t| now.wrapping_sub(t) >= STATUS_PERIOD_MS)
            })
            .unwrap_or(false);
        if due {
            let mut nf = NodeFacts::default();
            role.ui_facts(&mut nf, rtc);
            let tx_open = sys.radio.tx_gate().is_open();
            let name_len = convert::c_str(&nf.name).len();
            self.with(|s| {
                let up = u32::try_from(s.uptime_ms / 1000).unwrap_or(u32::MAX);
                let st = build_status(&nf, facts, rtc, tx_open, up);
                s.last_status_ms = Some(now);
                s.own_name_len = name_len;
                if s.status.as_ref() != Some(&st) {
                    s.status = Some(st);
                    bump(&mut s.revs.status);
                }
            });
        }

        let moved = self
            .with(|s| s.revs != revs0 || s.events_pushed != events0)
            .unwrap_or(false);
        if moved {
            self.changed.signal(());
        }
    }

    /// Copies the contact and channel tables (built outside the lock, swapped in under it).
    fn copy_tables(&self, role: &mut dyn UiRole, table_gen: u32) {
        let mut contacts: Vec<CContact> = Vec::new();
        let mut ok = true;
        role.ui_for_each_contact(&mut |c| {
            if !ok {
                return;
            }
            if contacts.len() == contacts.capacity() && contacts.try_reserve(32).is_err() {
                ok = false;
                return;
            }
            let mut prefix = [0; 6];
            prefix.copy_from_slice(&c.id.pub_key[..6]);
            let mut key8 = [0; 8];
            key8.copy_from_slice(&c.id.pub_key[..8]);
            contacts.push(CContact {
                prefix,
                key8,
                name: convert::name(&c.name),
                kind: convert::contact_kind(c.adv_type),
                lastmod: c.lastmod,
                path: convert::path_info(c.out_path_len),
            });
        });
        if !ok {
            ::log::warn!("ui: no memory for the contact list");
        }
        contacts.sort_unstable_by_key(|c| core::cmp::Reverse(c.lastmod));
        let mut channels: Vec<CChannel> = Vec::new();
        role.ui_for_each_channel(&mut |i, d| {
            if channels.try_reserve(1).is_ok() {
                channels.push(CChannel {
                    idx: i,
                    name: convert::name(&d.name),
                    kind: convert::channel_kind(d),
                });
            }
        });
        let old = self.with(|s| {
            s.tables_gen = Some(table_gen);
            bump(&mut s.revs.contacts);
            bump(&mut s.revs.channels);
            bump(&mut s.revs.convs);
            (
                core::mem::replace(&mut s.contacts, contacts),
                core::mem::replace(&mut s.channels, channels),
            )
        });
        // The old lists are freed here, outside the lock.
        drop(old);
    }
}

/// Feeds the tap into the history, one short lock per entry.
struct Sink<'a>(&'a UiBridge);

impl TapSink for Sink<'_> {
    fn message(&mut self, m: &TapMsg<'_>) {
        self.0.with(|s| s.on_message(m));
    }
    fn acked(&mut self, ack: u32, _rtt_ms: u32) {
        self.0.with(|s| s.on_ack(ack));
    }
    fn dropped(&mut self, n: u16) {
        ::log::warn!("ui: {n} tap entries lost (ring full)");
    }
}

/// Drops what the tap recorded (no history to put it in).
struct Discard;

impl TapSink for Discard {
    fn message(&mut self, _m: &TapMsg<'_>) {}
    fn acked(&mut self, _ack: u32, _rtt_ms: u32) {}
    fn dropped(&mut self, _n: u16) {}
}

/// The UI task's handle on a [`UiBridge`]. List reads copy [`READ_BATCH`] items at a time under
/// the bridge's lock and call the closure outside it, so a closure may allocate or call back
/// into the handle. A list that changes during a read may show an item twice or miss one; the
/// UI re-reads when the revision moves.
#[derive(Clone, Copy)]
pub struct UiHandle(&'static UiBridge);

impl core::fmt::Debug for UiHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("UiHandle")
    }
}

impl UiHandle {
    /// Hands `make(state, i)` for every `i` below `len(state)` to `f`: [`READ_BATCH`] items are
    /// built per lock into a buffer reserved beforehand, and `f` runs outside the lock.
    fn batched<T>(
        &self,
        len: impl Fn(&State) -> usize,
        make: impl Fn(&State, usize) -> T,
        f: &mut dyn FnMut(&T),
    ) {
        let mut buf: Vec<T> = Vec::new();
        if buf.try_reserve_exact(READ_BATCH).is_err() {
            return;
        }
        let mut i = 0;
        loop {
            let more = self
                .0
                .with(|s| {
                    let end = len(s).min(i + READ_BATCH);
                    while i < end {
                        buf.push(make(s, i));
                        i += 1;
                    }
                    i < len(s)
                })
                .unwrap_or(false);
            for x in buf.drain(..) {
                f(&x);
            }
            if !more {
                return;
            }
        }
    }

    fn queue_send(&self, conv: ConvId, text: &str) -> Result<MsgId, SendError> {
        let text = core::str::from_utf8(convert::c_str(text.as_bytes())).unwrap_or("");
        if text.is_empty() {
            return Err(SendError::Empty);
        }
        let r = self
            .0
            .with(|s| {
                if text.len() > s.max_text(conv) {
                    return Err(SendError::TooLong);
                }
                if s.status.as_ref().map(|st| st.radio.state) == Some(RadioState::TxOff) {
                    return Err(SendError::TxOff);
                }
                let pending = match conv {
                    ConvId::Dm(p) => {
                        if s.contact(&p).is_none() {
                            return Err(SendError::NotFound);
                        }
                        Pending::Dm {
                            id: MsgId(0),
                            to: p,
                            attempt: 0,
                            ts: None,
                        }
                    }
                    ConvId::Channel(i) => {
                        if s.channel(i).is_none() {
                            return Err(SendError::NotFound);
                        }
                        Pending::Channel {
                            id: MsgId(0),
                            idx: i,
                        }
                    }
                };
                if s.pending.is_full() {
                    return Err(SendError::Busy);
                }
                let time = s.rtc_now;
                let id = s.store(NewEntry {
                    conv,
                    outgoing: true,
                    sender: Name::new(),
                    time,
                    text,
                    delivery: Some(Delivery::Sending),
                    route: em_ui::model::Route::Unknown,
                    snr_x4: None,
                });
                let pending = match pending {
                    Pending::Dm {
                        to, attempt, ts, ..
                    } => Pending::Dm {
                        id,
                        to,
                        attempt,
                        ts,
                    },
                    Pending::Channel { idx, .. } => Pending::Channel { id, idx },
                    a @ Pending::Advert { .. } => a,
                };
                s.queue(pending)?;
                s.touch(conv, id, time, false);
                Ok(id)
            })
            .unwrap_or(Err(SendError::Busy));
        if r.is_ok() {
            self.0.mesh.raise(MeshEvent::TIMER);
        }
        r
    }
}

impl UiNode for UiHandle {
    fn revisions(&self) -> Revisions {
        self.0.with(|s| s.revs).unwrap_or_default()
    }

    fn status(&self) -> NodeStatus {
        self.0
            .with(|s| {
                let mut st = s.status.clone().unwrap_or_else(empty_status);
                st.unread_total = s.unread_total();
                st
            })
            .unwrap_or_else(empty_status)
    }

    fn for_each_conversation(&self, f: &mut dyn FnMut(&ConvSummary)) {
        self.batched(|s| s.convs.len(), |s, i| s.summary(&s.convs[i]), f);
    }

    fn for_each_contact(&self, f: &mut dyn FnMut(&ContactSummary)) {
        self.batched(
            |s| s.contacts.len(),
            |s, i| {
                let c = &s.contacts[i];
                ContactSummary {
                    prefix: c.prefix,
                    key_prefix8: c.key8,
                    name: c.name.clone(),
                    kind: c.kind,
                    last_heard_age_s: (c.lastmod != 0).then(|| s.rtc_now.saturating_sub(c.lastmod)),
                    path: c.path,
                    can_chat: c.kind == ContactKind::Companion,
                }
            },
            f,
        );
    }

    fn for_each_channel(&self, f: &mut dyn FnMut(&ChannelSummary)) {
        self.batched(
            |s| s.channels.len(),
            |s, i| {
                let ch = &s.channels[i];
                let conv = s.convs.iter().find(|c| c.id == ConvId::Channel(ch.idx));
                ChannelSummary {
                    idx: ch.idx,
                    name: ch.name.clone(),
                    kind: ch.kind,
                    unread: conv.map_or(0, |c| c.unread),
                    last_time: conv.map(|c| c.last_time),
                }
            },
            f,
        );
    }

    fn messages(
        &self,
        conv: ConvId,
        before: Option<MsgId>,
        max: usize,
        f: &mut dyn FnMut(&Message),
    ) -> usize {
        if max == 0 {
            return 0;
        }
        let mut buf: Vec<Message> = Vec::new();
        if buf.try_reserve_exact(READ_BATCH.min(max)).is_err() {
            return 0;
        }
        let Some(end) = self.0.with(|s| s.hist.end_before(before)) else {
            return 0;
        };
        // Walk back to the oldest message of the page, SCAN_CHUNK slots per lock.
        let (mut cur, mut found) = (end, 0);
        loop {
            match self.0.with(|s| {
                s.hist
                    .scan_back(conv, &mut cur, &mut found, max, SCAN_CHUNK)
            }) {
                None => return 0,
                Some(true) => break,
                Some(false) => {}
            }
        }
        // Then hand the page over oldest first, a batch per lock, the closure outside it.
        let mut n = 0;
        loop {
            let done = self
                .0
                .with(|s| {
                    s.hist
                        .copy_forward(conv, &mut cur, end, &mut buf, SCAN_CHUNK)
                })
                .unwrap_or(true);
            for m in buf.drain(..) {
                if n < max {
                    f(&m);
                    n += 1;
                }
            }
            if done || n >= max {
                return n;
            }
        }
    }

    fn message(&self, id: MsgId) -> Option<Message> {
        self.0
            .with(|s| s.hist.get(id).map(history::Entry::to_message))
            .flatten()
    }

    fn max_text_bytes(&self, conv: ConvId) -> usize {
        self.0.with(|s| s.max_text(conv)).unwrap_or(0)
    }

    fn take_event(&mut self) -> Option<NodeEvent> {
        self.0.with(|s| s.events.pop_front()).flatten()
    }

    fn send_text(&mut self, conv: ConvId, text: &str) -> Result<MsgId, SendError> {
        self.queue_send(conv, text)
    }

    fn retry(&mut self, id: MsgId) -> Result<(), SendError> {
        let r = self
            .0
            .with(|s| {
                let e = s.hist.get(id).ok_or(SendError::NotFound)?;
                let ConvId::Dm(to) = e.conv else {
                    return Err(SendError::NotFound);
                };
                if !e.outgoing || e.delivery != Some(Delivery::Failed) {
                    return Err(SendError::NotFound);
                }
                let attempt = if e.ts_known {
                    e.attempt.saturating_add(1)
                } else {
                    // Never sent (refused before it went out): a first attempt again.
                    0
                };
                if attempt > 3 && e.text_len() > MAX_TEXT_LEN - 2 {
                    return Err(SendError::TooLong);
                }
                let ts = e.ts_known.then_some(e.time);
                s.queue(Pending::Dm {
                    id,
                    to,
                    attempt,
                    ts,
                })?;
                s.set_delivery(id, Delivery::Sending);
                Ok(())
            })
            .unwrap_or(Err(SendError::Busy));
        if r.is_ok() {
            self.0.mesh.raise(MeshEvent::TIMER);
        }
        r
    }

    fn mark_read(&mut self, conv: ConvId) {
        self.0.with(|s| {
            if let Some(c) = s.convs.iter_mut().find(|c| c.id == conv)
                && c.unread != 0
            {
                c.unread = 0;
                bump(&mut s.revs.convs);
                bump(&mut s.revs.status);
                if matches!(conv, ConvId::Channel(_)) {
                    bump(&mut s.revs.channels);
                }
            }
        });
    }

    fn send_advert(&mut self, kind: AdvertKind) {
        let flood = kind == AdvertKind::Flood;
        let queued = self.0.with(|s| match s.queue(Pending::Advert { flood }) {
            Ok(()) => true,
            Err(e) => {
                s.event(NodeEvent::AdvertDone(Err(e)));
                false
            }
        });
        match queued {
            Some(true) => self.0.mesh.raise(MeshEvent::TIMER),
            Some(false) => self.0.changed.signal(()),
            // No state: nothing can hold the event either; the UI sees no answer.
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::boxed::Box;
    use std::collections::VecDeque;
    use std::string::String;
    use std::vec;
    use std::vec::Vec;

    use embermesh::testkit::Rig;
    use embermesh::tx_guard::TxGate;
    use embermesh::ui_tap::TapRing;
    use meshcore::chat::{ChannelDetails, ContactInfo};
    use meshcore::identity::Identity;

    use super::*;

    const RTC: u32 = 1_700_000_000;
    const BOB: [u8; 6] = [0xB0, 1, 2, 3, 4, 5];

    /// A role double: fixed tables, a tap ring the test fills, scripted command replies.
    struct Fake {
        contacts: Vec<ContactInfo>,
        channels: Vec<(u8, ChannelDetails)>,
        table_gen: u32,
        tap: TapRing,
        replies: VecDeque<UiReply>,
        /// (kind, attempt, ts, text) of each command run.
        ran: Vec<(&'static str, u8, Option<u32>, Vec<u8>)>,
        copies: u32,
        name: &'static [u8],
    }

    impl Fake {
        fn new() -> Self {
            let mut key = [0u8; 32];
            key[..6].copy_from_slice(&BOB);
            let mut bob = ContactInfo::new(Identity::new(key));
            bob.name[..3].copy_from_slice(b"Bob");
            bob.adv_type = meshcore::advert::ADV_TYPE_CHAT;
            bob.lastmod = RTC - 60;
            bob.out_path_len = meshcore::chat::OUT_PATH_UNKNOWN;
            let mut public = ChannelDetails::default();
            public.name[..6].copy_from_slice(b"Public");
            public.channel.secret[0] = 1;
            Self {
                contacts: vec![bob],
                channels: vec![(0, public)],
                table_gen: 1,
                tap: TapRing::new(),
                replies: VecDeque::new(),
                ran: Vec::new(),
                copies: 0,
                name: b"Node",
            }
        }
    }

    impl UiRole for Fake {
        fn ui_drain(&mut self, sink: &mut dyn TapSink) {
            self.tap.drain(sink);
        }
        fn ui_command(&mut self, cmd: &UiCommand<'_>, _sys: &mut Sys<'_>) -> UiReply {
            match *cmd {
                UiCommand::SendDm {
                    attempt, ts, text, ..
                } => self.ran.push(("dm", attempt, ts, text.to_vec())),
                UiCommand::SendChannel { text, .. } => {
                    self.ran.push(("ch", 0, None, text.to_vec()))
                }
                UiCommand::Advert { flood } => {
                    self.ran
                        .push((if flood { "flood" } else { "zero" }, 0, None, Vec::new()))
                }
            }
            self.replies
                .pop_front()
                .unwrap_or(UiReply::Refused(UiRefusal::NoPacket))
        }
        fn ui_tables_gen(&self) -> u32 {
            self.table_gen
        }
        fn ui_for_each_contact(&mut self, f: &mut dyn FnMut(&ContactInfo)) {
            self.copies += 1;
            self.contacts.iter().for_each(f);
        }
        fn ui_for_each_channel(&mut self, f: &mut dyn FnMut(u8, &ChannelDetails)) {
            for (i, d) in &self.channels {
                f(*i, d);
            }
        }
        fn ui_facts(&mut self, out: &mut NodeFacts, _rtc_now: u32) {
            out.name[..self.name.len()].copy_from_slice(self.name);
            out.freq_khz = 869_618;
            out.clock_valid = true;
            out.contacts = self.contacts.len() as u16;
        }
    }

    const FACTS: PlatformFacts = PlatformFacts {
        firmware: "fw",
        build: "b",
        battery: None,
        ble: BleInfo {
            enabled: true,
            connected: false,
            bonded: None,
            pin: None,
        },
        radio_state: None,
    };

    struct T {
        bridge: &'static UiBridge,
        ui: UiHandle,
        role: Fake,
        rig: Rig,
        t: u32,
        revs: Vec<Revisions>,
    }

    impl T {
        fn new() -> Self {
            Self::with_cap(HISTORY_CAP)
        }

        fn with_cap(cap: usize) -> Self {
            let mesh: &'static MeshSignals = Box::leak(Box::new(MeshSignals::new()));
            let bridge: &'static UiBridge = Box::leak(Box::new(UiBridge::with_capacity(mesh, cap)));
            let mut rig = Rig::new();
            rig.rtc = embermesh::testkit::ManualRtc(RTC);
            rig.radio.gate = TxGate::Open;
            let mut t = Self {
                bridge,
                ui: bridge.handle(),
                role: Fake::new(),
                rig,
                t: 0,
                revs: Vec::new(),
            };
            t.x();
            t
        }

        /// One exchange at the current time, recording the revisions after it.
        fn x(&mut self) {
            self.rig.clock.set(self.t);
            let mut sys = self.rig.sys();
            self.bridge.exchange(&mut self.role, &mut sys, &FACTS);
            self.revs.push(self.ui.revisions());
        }

        fn events(&mut self) -> Vec<NodeEvent> {
            let mut v = Vec::new();
            while let Some(e) = self.ui.take_event() {
                v.push(e);
            }
            v
        }

        fn delivery(&self, id: MsgId) -> Option<Delivery> {
            self.ui.message(id).and_then(|m| m.delivery)
        }

        fn rx_dm(&mut self, text: &[u8]) {
            self.role.tap.push_msg(
                TapFrom::Contact(BOB),
                TXT_TYPE_PLAIN,
                RTC - 5,
                meshcore::chat::OUT_PATH_UNKNOWN,
                8,
                text,
            );
        }

        fn rx_ch(&mut self, text: &[u8]) {
            self.role
                .tap
                .push_msg(TapFrom::Channel(0), TXT_TYPE_PLAIN, RTC - 4, 2, -4, text);
        }

        /// Asserts every revision field only ever went up.
        fn assert_monotonic(&self) {
            for w in self.revs.windows(2) {
                let (a, b) = (w[0], w[1]);
                assert!(
                    b.status >= a.status
                        && b.convs >= a.convs
                        && b.contacts >= a.contacts
                        && b.channels >= a.channels
                        && b.messages >= a.messages,
                    "{a:?} -> {b:?}"
                );
            }
        }
    }

    fn sent(ack: u32, ts: u32, timeout_ms: u32) -> UiReply {
        UiReply::DmSent {
            ts,
            ack,
            flood: true,
            timeout_ms,
        }
    }

    #[test]
    fn nothing_works_before_the_first_exchange() {
        let mesh: &'static MeshSignals = Box::leak(Box::new(MeshSignals::new()));
        let b: &'static UiBridge = Box::leak(Box::new(UiBridge::new(mesh)));
        let mut ui = b.handle();
        assert_eq!(ui.revisions(), Revisions::default());
        assert_eq!(ui.send_text(ConvId::Dm(BOB), "x"), Err(SendError::Busy));
        assert_eq!(ui.status().radio.state, RadioState::Starting);
        assert_eq!(ui.max_text_bytes(ConvId::Dm(BOB)), 0);
        let mut n = 0;
        ui.for_each_conversation(&mut |_| n += 1);
        assert_eq!(n, 0);
        assert!(ui.take_event().is_none());
    }

    #[test]
    fn first_exchange_copies_tables_and_status() {
        let mut t = T::new();
        let st = t.ui.status();
        assert_eq!(st.name.as_str(), "Node");
        assert_eq!(st.firmware, "fw");
        assert_eq!(st.radio.state, RadioState::Ok);
        assert_eq!(st.clock, Some(RTC));
        let mut cs = Vec::new();
        t.ui.for_each_contact(&mut |c| cs.push(c.clone()));
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].name.as_str(), "Bob");
        assert_eq!(cs[0].last_heard_age_s, Some(60));
        assert_eq!(cs[0].path, PathInfo::Unknown);
        assert!(cs[0].can_chat);
        let mut chs = Vec::new();
        t.ui.for_each_channel(&mut |c| chs.push(c.clone()));
        assert_eq!(chs.len(), 1);
        assert_eq!(chs[0].kind, ChannelKind::Private);
        // The tables are copied again only when the counter moves.
        assert_eq!(t.role.copies, 1);
        t.x();
        assert_eq!(t.role.copies, 1);
        t.role.table_gen += 1;
        t.role.contacts[0].name[..3].copy_from_slice(b"Bea");
        let before = t.ui.revisions();
        t.x();
        assert_eq!(t.role.copies, 2);
        assert!(t.ui.revisions().contacts > before.contacts);
        t.ui.for_each_contact(&mut |c| assert_eq!(c.name.as_str(), "Bea"));
        t.assert_monotonic();
    }

    #[test]
    fn status_is_refreshed_at_most_every_second() {
        let mut t = T::new();
        let r0 = t.ui.revisions().status;
        t.role.name = b"Renamed";
        t.t += 500;
        t.x();
        assert_eq!(t.ui.status().name.as_str(), "Node", "too soon");
        t.t += 500;
        t.x();
        assert_eq!(t.ui.status().name.as_str(), "Renamed");
        assert!(t.ui.revisions().status > r0);
        assert_eq!(t.ui.status().uptime_s, 1);
        // A closed gate shows, and refuses sends at once.
        t.rig.radio.gate = TxGate::Unconfigured;
        t.t += 1000;
        t.x();
        assert_eq!(t.ui.status().radio.state, RadioState::TxOff);
        assert_eq!(t.ui.send_text(ConvId::Dm(BOB), "x"), Err(SendError::TxOff));
    }

    #[test]
    fn dm_goes_sending_sent_acked() {
        let mut t = T::new();
        let id = t.ui.send_text(ConvId::Dm(BOB), "hello").expect("queued");
        assert_eq!(t.delivery(id), Some(Delivery::Sending));
        let m = t.ui.message(id).expect("stored");
        assert!(m.outgoing && m.sender.is_empty() && m.text.as_str() == "hello");
        t.role.replies.push_back(sent(42, RTC + 1, 5000));
        t.x();
        assert_eq!(t.role.ran, [("dm", 0, None, b"hello".to_vec())]);
        assert_eq!(t.delivery(id), Some(Delivery::Sent));
        let m = t.ui.message(id).expect("stored");
        assert_eq!(m.time, RTC + 1);
        assert!(m.sent_as_flood);
        assert_eq!(
            t.events(),
            [NodeEvent::Delivery {
                id,
                state: Delivery::Sent
            }]
        );
        t.role.tap.push_ack(42, 800);
        t.t += 1000;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
        assert_eq!(
            t.events(),
            [NodeEvent::Delivery {
                id,
                state: Delivery::Acked
            }]
        );
        // No timeout after the ACK.
        t.t += 10_000;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
        // An unknown ACK changes nothing.
        t.role.tap.push_ack(7, 1);
        t.x();
        assert!(t.events().is_empty());
        t.assert_monotonic();
    }

    #[test]
    fn dm_without_ack_fails_at_the_timeout_then_retries() {
        let mut t = T::new();
        let id = t.ui.send_text(ConvId::Dm(BOB), "ping").expect("queued");
        t.role.replies.push_back(sent(42, RTC + 1, 3000));
        t.x();
        t.t += 2999;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Sent));
        t.t += 1;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
        t.events();

        // Retry: same timestamp, next attempt.
        assert_eq!(t.ui.retry(id), Ok(()));
        assert_eq!(t.delivery(id), Some(Delivery::Sending));
        assert_eq!(t.ui.retry(id), Err(SendError::NotFound), "not failed now");
        t.role.replies.push_back(sent(43, RTC + 1, 3000));
        t.x();
        assert_eq!(t.role.ran[1], ("dm", 1, Some(RTC + 1), b"ping".to_vec()));
        assert_eq!(t.delivery(id), Some(Delivery::Sent));
        // A late ACK of the first attempt still counts.
        t.role.tap.push_ack(42, 5000);
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
        // Only own failed DMs can be retried.
        assert_eq!(t.ui.retry(MsgId(9999)), Err(SendError::NotFound));
        t.rx_dm(b"in");
        t.x();
        let incoming = MsgId(id.0 + 1);
        assert_eq!(t.ui.retry(incoming), Err(SendError::NotFound));
        t.assert_monotonic();
    }

    #[test]
    fn refused_send_fails_and_retries_as_a_first_attempt() {
        let mut t = T::new();
        let id = t.ui.send_text(ConvId::Dm(BOB), "x").expect("queued");
        t.role
            .replies
            .push_back(UiReply::Refused(UiRefusal::NoPacket));
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
        assert_eq!(
            t.events(),
            [NodeEvent::Delivery {
                id,
                state: Delivery::Failed
            }]
        );
        t.ui.retry(id).expect("retry");
        t.role.replies.push_back(sent(1, RTC, 100));
        t.x();
        assert_eq!(t.role.ran[1].1, 0, "never sent: attempt 0 again");
        assert_eq!(t.role.ran[1].2, None, "the role picks the timestamp");

        // A refused channel message fails too.
        let c = t.ui.send_text(ConvId::Channel(0), "y").expect("queued");
        t.role.replies.push_back(UiReply::Refused(UiRefusal::TxOff));
        t.x();
        assert_eq!(t.delivery(c), Some(Delivery::Failed));
    }

    #[test]
    fn channel_send_ends_at_sent() {
        let mut t = T::new();
        let id = t.ui.send_text(ConvId::Channel(0), "all").expect("queued");
        t.role
            .replies
            .push_back(UiReply::ChannelSent { ts: RTC + 9 });
        t.x();
        assert_eq!(t.role.ran, [("ch", 0, None, b"all".to_vec())]);
        assert_eq!(t.delivery(id), Some(Delivery::Sent));
        assert_eq!(t.ui.message(id).map(|m| m.time), Some(RTC + 9));
        t.t += 60_000;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Sent), "no ACK, no timeout");
    }

    #[test]
    fn send_checks_and_the_busy_queue() {
        let mut t = T::new();
        assert_eq!(t.ui.max_text_bytes(ConvId::Dm(BOB)), 160);
        assert_eq!(t.ui.max_text_bytes(ConvId::Channel(0)), 160 - 6);
        assert_eq!(t.ui.send_text(ConvId::Dm(BOB), ""), Err(SendError::Empty));
        assert_eq!(
            t.ui.send_text(ConvId::Dm(BOB), "\0x"),
            Err(SendError::Empty)
        );
        let long: String = "a".repeat(155);
        assert_eq!(
            t.ui.send_text(ConvId::Channel(0), &long),
            Err(SendError::TooLong)
        );
        assert!(t.ui.send_text(ConvId::Dm(BOB), &long).is_ok());
        assert_eq!(
            t.ui.send_text(ConvId::Dm(BOB), &"a".repeat(161)),
            Err(SendError::TooLong)
        );
        assert_eq!(
            t.ui.send_text(ConvId::Dm([9; 6]), "x"),
            Err(SendError::NotFound)
        );
        assert_eq!(
            t.ui.send_text(ConvId::Channel(7), "x"),
            Err(SendError::NotFound)
        );
        for _ in 0..3 {
            assert!(t.ui.send_text(ConvId::Channel(0), "x").is_ok());
        }
        let msgs = t.ui.revisions().messages;
        assert_eq!(
            t.ui.send_text(ConvId::Channel(0), "x"),
            Err(SendError::Busy)
        );
        assert_eq!(
            t.ui.revisions().messages,
            msgs,
            "a refused send stores nothing"
        );
        t.ui.send_advert(AdvertKind::Flood);
        assert_eq!(t.events(), [NodeEvent::AdvertDone(Err(SendError::Busy))]);
        t.x();
        assert_eq!(t.role.ran.len(), 4, "the queue drains in one exchange");
    }

    #[test]
    fn advert_results_arrive_as_events() {
        let mut t = T::new();
        t.ui.send_advert(AdvertKind::ZeroHop);
        t.role.replies.push_back(UiReply::AdvertSent);
        t.x();
        assert_eq!(t.role.ran[0].0, "zero");
        assert_eq!(t.events(), [NodeEvent::AdvertDone(Ok(()))]);
        t.ui.send_advert(AdvertKind::Flood);
        t.role.replies.push_back(UiReply::Refused(UiRefusal::TxOff));
        t.x();
        assert_eq!(t.role.ran[1].0, "flood");
        assert_eq!(t.events(), [NodeEvent::AdvertDone(Err(SendError::TxOff))]);
    }

    #[test]
    fn incoming_messages_count_unread_until_marked_read() {
        let mut t = T::new();
        t.rx_dm(b"one");
        t.rx_dm(b"two");
        t.rx_ch(b"alice: hi there");
        let before = t.ui.revisions();
        t.x();
        let after = t.ui.revisions();
        assert!(after.messages > before.messages && after.convs > before.convs);
        assert!(after.status > before.status && after.channels > before.channels);
        let ev = t.events();
        assert_eq!(ev.len(), 3);
        assert!(matches!(
            ev[0],
            NodeEvent::NewMessage {
                conv: ConvId::Dm(BOB),
                ..
            }
        ));
        assert_eq!(t.ui.status().unread_total, 3);
        let mut convs = Vec::new();
        t.ui.for_each_conversation(&mut |c| convs.push(c.clone()));
        assert_eq!(convs.len(), 2);
        assert_eq!(convs[0].id, ConvId::Channel(0), "newest first");
        assert_eq!(convs[0].unread, 1);
        assert_eq!(convs[0].preview.as_str(), "hi there");
        assert_eq!(convs[0].preview_sender.as_str(), "alice");
        assert_eq!(convs[1].name.as_str(), "Bob");
        assert_eq!(convs[1].unread, 2);
        assert_eq!(convs[1].kind, ConvKind::Dm(ContactKind::Companion));
        let mut msgs = Vec::new();
        t.ui.messages(ConvId::Channel(0), None, 10, &mut |m| msgs.push(m.clone()));
        assert_eq!(msgs[0].sender.as_str(), "alice");
        assert_eq!(msgs[0].text.as_str(), "hi there");
        assert_eq!(msgs[0].route, em_ui::model::Route::Flood { hops: 2 });
        assert_eq!(msgs[0].snr_x4, Some(-4));
        assert_eq!(msgs[0].delivery, None);
        let mut dms = Vec::new();
        t.ui.messages(ConvId::Dm(BOB), None, 10, &mut |m| dms.push(m.text.clone()));
        assert_eq!(dms, ["one", "two"]);
        let mut chs = Vec::new();
        t.ui.for_each_channel(&mut |c| chs.push(c.clone()));
        assert_eq!((chs[0].unread, chs[0].last_time), (1, Some(RTC - 4)));

        let r = t.ui.revisions();
        t.ui.mark_read(ConvId::Dm(BOB));
        assert_eq!(t.ui.status().unread_total, 1);
        let r2 = t.ui.revisions();
        assert!(r2.convs > r.convs && r2.status > r.status);
        t.ui.mark_read(ConvId::Dm(BOB));
        assert_eq!(t.ui.revisions(), r2, "already read: nothing moves");
        t.ui.mark_read(ConvId::Channel(0));
        assert_eq!(t.ui.status().unread_total, 0);
        assert!(t.ui.revisions().channels > r2.channels);
        // Own messages are never unread.
        t.ui.send_text(ConvId::Dm(BOB), "reply").expect("queued");
        assert_eq!(t.ui.status().unread_total, 0);
        // CLI traffic is not shown.
        t.role.tap.push_msg(
            TapFrom::Contact(BOB),
            meshcore::txt::TXT_TYPE_CLI_DATA,
            1,
            0,
            0,
            b"cli",
        );
        t.x();
        assert!(
            t.events()
                .iter()
                .all(|e| !matches!(e, NodeEvent::NewMessage { .. }))
        );
        t.revs.push(t.ui.revisions());
        t.assert_monotonic();
    }

    #[test]
    fn unknown_senders_and_hostile_text_are_shown_safely() {
        let mut t = T::new();
        let mut g = 0x1234_5678_u32;
        for len in [0usize, 1, 2, 33, 34, 35, 159, 160, 200] {
            let buf: Vec<u8> = (0..len)
                .map(|_| {
                    g ^= g << 13;
                    g ^= g >> 17;
                    g ^= g << 5;
                    g as u8
                })
                .collect();
            t.rx_ch(&buf);
            t.role
                .tap
                .push_msg(TapFrom::Contact([7; 6]), TXT_TYPE_PLAIN, 0, 0, 0, &buf);
            t.x();
        }
        let mut n = 0;
        t.ui.messages(ConvId::Channel(0), None, 100, &mut |m| {
            assert!(m.text.len() <= TEXT_MAX && m.sender.len() <= em_ui::model::NAME_MAX);
            n += 1;
        });
        assert_eq!(n, 9);
        let mut convs = Vec::new();
        t.ui.for_each_conversation(&mut |c| convs.push(c.clone()));
        let unknown = convs
            .iter()
            .find(|c| c.id == ConvId::Dm([7; 6]))
            .expect("listed");
        assert_eq!(unknown.name.as_str(), "070707070707");
        assert_eq!(unknown.kind, ConvKind::Dm(ContactKind::Unknown));
        // A channel the table does not hold.
        t.role
            .tap
            .push_msg(TapFrom::Channel(9), TXT_TYPE_PLAIN, 0, 0, 0, b"x");
        t.x();
        let mut name = Name::new();
        t.ui.for_each_conversation(&mut |c| {
            if c.id == ConvId::Channel(9) {
                name = c.name.clone();
            }
        });
        assert_eq!(name.as_str(), "Channel 9");
    }

    #[test]
    fn history_evicts_oldest_and_forgets_its_send() {
        let mut t = T::with_cap(3);
        let first = t.ui.send_text(ConvId::Dm(BOB), "old").expect("queued");
        t.role.replies.push_back(sent(5, RTC, 100_000));
        t.x();
        for i in 0..3u8 {
            t.rx_dm(&[b'a' + i]);
        }
        t.x();
        assert!(t.ui.message(first).is_none(), "evicted");
        let mut v = Vec::new();
        t.ui.messages(ConvId::Dm(BOB), None, 10, &mut |m| v.push(m.text.clone()));
        assert_eq!(v, ["a", "b", "c"]);
        // Its ACK no longer finds anything.
        t.events();
        t.role.tap.push_ack(5, 1);
        t.x();
        assert!(
            t.events()
                .iter()
                .all(|e| !matches!(e, NodeEvent::Delivery { .. }))
        );
    }

    #[test]
    fn exchange_signals_changes_and_queued_sends_wake_the_mesh() {
        let mut t = T::new();
        // Nothing moved: no signal.
        t.bridge.changed.reset();
        t.t += 10;
        t.x();
        assert!(!t.bridge.changed.signaled());
        t.rx_dm(b"x");
        t.x();
        assert!(t.bridge.changed.signaled());
        t.ui.send_text(ConvId::Dm(BOB), "y").expect("queued");
        assert!(t.bridge.mesh.take().contains(MeshEvent::TIMER));
        t.role.replies.push_back(sent(1, RTC, 10));
        t.x();
        assert!(
            t.bridge.mesh.take().contains(MeshEvent::TIMER),
            "after running a command the role must step"
        );
    }

    #[test]
    fn a_callback_runs_outside_the_lock_and_may_call_back() {
        let mut t = T::new();
        t.rx_dm(b"x");
        t.x();
        let ui = t.ui;
        let mut inner = None;
        ui.for_each_conversation(&mut |_| inner = Some(ui.revisions()));
        assert_eq!(inner, Some(ui.revisions()));
        let mut n = 0;
        ui.messages(ConvId::Dm(BOB), None, 10, &mut |m| {
            assert_eq!(ui.message(m.id).as_ref(), Some(m));
            n += 1;
        });
        assert_eq!(n, 1);
    }

    #[test]
    fn late_ack_during_a_pending_retry_wins_and_the_retry_is_not_sent() {
        let mut t = T::new();
        let id = t.ui.send_text(ConvId::Dm(BOB), "ping").expect("queued");
        t.role.replies.push_back(sent(42, RTC + 1, 1000));
        t.x();
        t.t += 1000;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
        t.ui.retry(id).expect("retry");
        // The first attempt's ACK arrives before the retry ran.
        t.role.tap.push_ack(42, 1500);
        t.role.replies.push_back(sent(43, RTC + 1, 1000));
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
        assert_eq!(t.role.ran.len(), 1, "only the first attempt went out");
        // Nothing later takes Acked back.
        t.t += 5000;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
        assert_eq!(t.ui.retry(id), Err(SendError::NotFound));
    }

    #[test]
    fn a_peers_retried_dm_shows_once() {
        let mut t = T::new();
        for _ in 0..3 {
            t.rx_dm(b"same words");
        }
        t.x();
        assert_eq!(t.ui.status().unread_total, 1);
        let news = t
            .events()
            .iter()
            .filter(|e| matches!(e, NodeEvent::NewMessage { .. }))
            .count();
        assert_eq!(news, 1);
        // Another text, or the same text at another time, is a new message.
        t.rx_dm(b"other words");
        t.role.tap.push_msg(
            TapFrom::Contact(BOB),
            TXT_TYPE_PLAIN,
            RTC - 1,
            0,
            0,
            b"same words",
        );
        t.x();
        assert_eq!(t.ui.status().unread_total, 3);
        // Channel messages are not merged (different senders can say the same thing at once).
        t.rx_ch(b"a: hi");
        t.rx_ch(b"a: hi");
        t.x();
        assert_eq!(t.ui.status().unread_total, 5);
    }

    #[test]
    fn paged_reads_match_a_single_pass_over_the_history() {
        let mut t = T::with_cap(300);
        // 400 messages over three conversations: the ring wraps.
        for i in 0..400u32 {
            let s = std::format!("m{i}");
            match i % 3 {
                0 => t.rx_dm(s.as_bytes()),
                1 => t.rx_ch(std::format!("x: {s}").as_bytes()),
                _ => t.role.tap.push_msg(
                    TapFrom::Contact([7; 6]),
                    TXT_TYPE_PLAIN,
                    i,
                    0,
                    0,
                    s.as_bytes(),
                ),
            }
            if i % 7 == 0 {
                t.x();
            }
        }
        t.x();
        let mut ids = Vec::new();
        t.ui.messages(ConvId::Dm([7; 6]), None, 1000, &mut |m| ids.push(m.id));
        for conv in [ConvId::Dm(BOB), ConvId::Channel(0), ConvId::Dm([7; 6])] {
            for before in [
                None,
                Some(ids[10]),
                Some(ids[0]),
                Some(MsgId(1)),
                Some(MsgId(99_999)),
            ] {
                for max in [0, 1, 7, 8, 9, 50, 500] {
                    let mut got = Vec::new();
                    let n = t.ui.messages(conv, before, max, &mut |m| got.push(m.id));
                    let want = t
                        .bridge
                        .with(|s| {
                            let mut w = Vec::new();
                            s.hist.messages(conv, before, max, &mut |e| w.push(e.id));
                            w
                        })
                        .unwrap_or_default();
                    assert_eq!(got, want, "{conv:?} {before:?} {max}");
                    assert_eq!(n, got.len());
                }
            }
        }
    }

    #[test]
    fn conversations_are_capped_and_forgotten_once_empty() {
        let mut t = T::with_cap(3);
        // A conversation whose messages are all evicted and that has nothing unread goes.
        t.rx_dm(b"old");
        t.x();
        t.ui.mark_read(ConvId::Dm(BOB));
        for i in 0..3u8 {
            t.role
                .tap
                .push_msg(TapFrom::Channel(i), TXT_TYPE_PLAIN, 0, 0, 0, b"a: b");
        }
        t.x();
        let mut convs = Vec::new();
        t.ui.for_each_conversation(&mut |c| convs.push(c.id));
        assert!(!convs.contains(&ConvId::Dm(BOB)), "{convs:?}");
        assert_eq!(convs.len(), 3);

        // Never more than CONVS_CAP; unread ones are kept over read ones.
        let mut t = T::with_cap(1000);
        for i in 0..(CONVS_CAP as u32 + 20) {
            let mut p = [0u8; 6];
            p[..4].copy_from_slice(&i.to_le_bytes());
            t.role
                .tap
                .push_msg(TapFrom::Contact(p), TXT_TYPE_PLAIN, i, 0, 0, b"hi");
            if i % 6 == 0 {
                t.x();
            }
            if i == 0 {
                t.x();
                // The very first conversation stays unread; read the rest as they come.
            } else {
                t.x();
                t.ui.mark_read(ConvId::Dm(p));
            }
        }
        let mut n = 0;
        let mut first_kept = false;
        t.ui.for_each_conversation(&mut |c| {
            n += 1;
            first_kept |= c.id == ConvId::Dm([0; 6]);
        });
        assert_eq!(n, CONVS_CAP);
        assert!(first_kept, "the unread conversation survives");
        assert_eq!(t.ui.status().unread_total, 1);
    }

    // ---- with real companions ---------------------------------------------------------------

    mod live {
        use meshcore::companion::{
            CMD_APP_START, CMD_DEVICE_QUERY, CMD_SEND_SELF_ADVERT, CMD_SEND_TXT_MSG,
        };
        use meshcore::rng::{CryptoRng, Rng};

        use embermesh::cli::CliCaps;
        use embermesh::datastore::CompanionStore;
        use embermesh::prefs::{BuildDefaults, NodePrefs};
        use embermesh::role::{BootCfg, BootInPlace, Role};
        use embermesh::roles::companion::CompanionRole;
        use embermesh::storage::ram::{RamStorage, block_on};
        use embermesh::testkit::{ManualRtc, QueueRadio, XorShiftRng};

        use super::*;

        use std::cell::RefCell as Cell2;
        use std::rc::Rc;

        use meshcore::consts::MAX_TRANS_UNIT;
        use meshcore::radio::{Radio, RxMeta, TxOutcome, TxStartError};

        /// A queue radio the test can still reach while the role owns it.
        #[derive(Clone)]
        struct Shared(Rc<Cell2<QueueRadio<32>>>);

        impl Radio for Shared {
            fn recv_raw(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
                self.0.borrow_mut().recv_raw(buf)
            }
            fn est_airtime_ms(&self, len: usize) -> u32 {
                self.0.borrow().est_airtime_ms(len)
            }
            fn packet_score(&self, snr: f32, len: usize) -> f32 {
                self.0.borrow().packet_score(snr, len)
            }
            fn start_send_raw(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
                self.0.borrow_mut().start_send_raw(frame)
            }
            fn take_send_outcome(&mut self) -> Option<TxOutcome> {
                self.0.borrow_mut().take_send_outcome()
            }
            fn is_tx_active(&self) -> bool {
                self.0.borrow().is_tx_active()
            }
            fn on_send_finished(&mut self) {
                self.0.borrow_mut().on_send_finished();
            }
            fn is_in_recv_mode(&self) -> bool {
                self.0.borrow().is_in_recv_mode()
            }
            fn is_receiving(&mut self) -> bool {
                self.0.borrow_mut().is_receiving()
            }
        }

        type Comp = CompanionRole<Shared, 24, 4>;

        struct TestCrypto(XorShiftRng);
        impl Rng for TestCrypto {
            fn fill_bytes(&mut self, d: &mut [u8]) {
                self.0.fill_bytes(d);
            }
        }
        impl CryptoRng for TestCrypto {}

        struct Node {
            role: Box<Comp>,
            radio: Shared,
            rig: Rig,
            bridge: &'static UiBridge,
            t: u32,
        }

        impl Node {
            fn new(seed: u64) -> Self {
                let b = BuildDefaults::default();
                let mut p = NodePrefs::companion(&b);
                p.v_contact_enabled = 0;
                let mut store = RamStorage::<12, 6144>::new();
                block_on(CompanionStore::new(&mut store, b).save_prefs(&p)).expect("prefs");
                let cfg = BootCfg {
                    firmware_version: "test",
                    build_date: "test",
                    manufacturer: "test",
                    build: b,
                    cli_caps: CliCaps::repeater(),
                    build_epoch: 0,
                    adv_blob_slots: 20,
                };
                let mut rig = Rig::new();
                rig.rtc = ManualRtc(RTC);
                rig.rng = XorShiftRng(seed);
                let radio = Shared(Rc::new(Cell2::new(QueueRadio::new())));
                let mut role = Box::new(Comp::blank(radio.clone()));
                block_on(role.boot_in_place(
                    &mut store,
                    &cfg,
                    &mut rig.sys(),
                    &mut TestCrypto(XorShiftRng(seed ^ 0x5555)),
                ))
                .expect("boot");
                rig.link.connect();
                let mesh: &'static MeshSignals = Box::leak(Box::new(MeshSignals::new()));
                let bridge = Box::leak(Box::new(UiBridge::new(mesh)));
                let mut n = Self {
                    role,
                    radio,
                    rig,
                    bridge,
                    t: 0,
                };
                n.step();
                n
            }

            /// One mesh iteration as the mesh task runs it: a step, then the UI exchange.
            fn step(&mut self) {
                self.rig.clock.set(self.t);
                let mut sys = self.rig.sys();
                self.role
                    .on_event(MeshEvent::LINK_RX | MeshEvent::TIMER, &mut sys);
                if let Some(u) = self.role.ui_role() {
                    self.bridge.exchange(u, &mut sys, &FACTS);
                }
                while self.rig.link.pop_tx().is_some() {}
            }

            fn cmd(&mut self, f: &[u8]) {
                assert!(self.rig.link.push_rx(f));
                self.step();
            }

            fn key(&self) -> [u8; 32] {
                self.role.identity().pub_key
            }

            fn prefix(&self) -> [u8; 6] {
                let mut p = [0; 6];
                p.copy_from_slice(&self.key()[..6]);
                p
            }
        }

        fn run(a: &mut Node, b: &mut Node, ms: u32) {
            for _ in 0..ms / 10 {
                a.t += 10;
                b.t += 10;
                a.step();
                b.step();
                let mut fa = Vec::new();
                while let Some(f) = a.radio.0.borrow_mut().tx_log.pop_front() {
                    fa.push(f);
                }
                let mut fb = Vec::new();
                while let Some(f) = b.radio.0.borrow_mut().tx_log.pop_front() {
                    fb.push(f);
                }
                for f in fa {
                    b.radio.0.borrow_mut().push_rx(&f, 32, -60);
                }
                for f in fb {
                    a.radio.0.borrow_mut().push_rx(&f, 32, -60);
                }
            }
        }

        #[test]
        fn a_received_dm_lands_in_the_history_and_a_ui_send_is_acked() {
            let mut a = Node::new(1);
            let mut b = Node::new(2);
            for n in [&mut a, &mut b] {
                n.cmd(&[CMD_DEVICE_QUERY, 3]);
                n.cmd(&[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b'a']);
            }
            a.cmd(&[CMD_SEND_SELF_ADVERT, 1]);
            run(&mut a, &mut b, 2000);
            b.cmd(&[CMD_SEND_SELF_ADVERT, 1]);
            run(&mut a, &mut b, 2000);

            // B's app sends A a DM: it shows in A's UI.
            let mut f = vec![CMD_SEND_TXT_MSG, TXT_TYPE_PLAIN, 0];
            f.extend_from_slice(&(RTC + 3).to_le_bytes());
            f.extend_from_slice(&a.key()[..6]);
            f.extend_from_slice(b"hello from b");
            b.cmd(&f);
            run(&mut a, &mut b, 3000);
            let mut ua = a.bridge.handle();
            let mut got = Vec::new();
            ua.messages(ConvId::Dm(b.prefix()), None, 10, &mut |m| {
                got.push(m.clone())
            });
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].text.as_str(), "hello from b");
            assert_eq!(got[0].time, RTC + 3);
            assert!(!got[0].outgoing);
            assert_eq!(ua.status().unread_total, 1);

            // A's UI answers: the packet goes out, B gets it, B's ACK marks it Acked.
            let id = ua
                .send_text(ConvId::Dm(b.prefix()), "hi from a")
                .expect("queued");
            run(&mut a, &mut b, 4000);
            assert_eq!(
                ua.message(id).and_then(|m| m.delivery),
                Some(Delivery::Acked)
            );
            let ub = b.bridge.handle();
            let mut got = Vec::new();
            ub.messages(ConvId::Dm(a.prefix()), None, 10, &mut |m| {
                got.push(m.clone())
            });
            assert_eq!(got.last().map(|m| m.text.as_str()), Some("hi from a"));
        }
    }
}
