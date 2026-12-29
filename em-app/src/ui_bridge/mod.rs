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
//! The bridge also keeps the Radio packet log: the last [`PACKET_LOG`] received packets the tap
//! reported (type, sender, hops, SNR, RSSI, time; never a payload), newest first, with the
//! sender resolved to a contact name, else a hex key prefix or hash, at drain time.
//!
//! Settings changes from the screen (name, radio preset, TX power, restart) wait in a single slot
//! until the next exchange hands them to the role ([`UiRole::ui_setting`], which runs them as its
//! CLI would); the result comes back to the UI as a [`NodeEvent::Settings`]. The status names the
//! radio preset when the settings match one of em-ui's presets. The generic settings API (every
//! row of the Settings pages, [`em_ui::model::SettingId`]) is in the `settings` submodule; it
//! shares that single slot.
//!
//! Messages that an app on the card proposed and the owner confirmed (feature `apps`) are in the
//! `card_apps` submodule: they go out only to exactly the recipient the owner saw.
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

#[cfg(feature = "apps")]
mod card_apps;
mod convert;
mod history;
mod repeats;
#[cfg(any(test, feature = "sd"))]
pub mod sd;
mod settings;
mod small_sort;

#[cfg(any(test, feature = "sd"))]
pub use sd::{SD, SdShared, Snapshot, folder_list};

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;

#[cfg(feature = "apps")]
use em_ui::model::SendTarget;
use em_ui::model::{
    AdvertKind, Battery, BleInfo, ChannelKind, ChannelSummary, ContactKind, ContactSummary, ConvId,
    ConvKind, ConvSummary, Delivery, GpsStatus, Heard, Message, MsgId, Name, NodeEvent, NodeStatus,
    PacketInfo, PacketKind, PathInfo, RadioInfo, RadioParams, RadioState, Revisions, SendError,
    SettingsCommand, SettingsError, SettingsLimits, SettingsOutcome, SystemInfo, TEXT_MAX, UiNode,
};
use em_ui::model::{
    DisplayPrefs, KeyPrefix, SetError, SettingId, SettingResult, SettingState, SettingValue,
};
use em_ui::model::{HOPS_MAX, Hop, MsgDetail, TraceView};
#[cfg(test)]
use em_ui::model::{KeyList, Reason, SetOutcome, SettingKind};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use embermesh::role::{MeshEvent, Sys};
use embermesh::ui_tap::{
    NodeFacts, TAP_PATH, TapFrom, TapHeard, TapMsg, TapPacket, TapPktFrom, TapSent, TapSink,
    TapTrace, UiCommand, UiRefusal, UiReply, UiRole, UiSetting, UiSettingReply,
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
/// The System info reading ([`PlatformFacts::system`]) is refreshed at most this often, ms. It
/// costs more than the status (the platform walks its memory counters), and the app showing it
/// is not live.
pub const SYSTEM_PERIOD_MS: u32 = 5000;
/// Conversations kept; past it the oldest read one (else the oldest) is forgotten.
pub const CONVS_CAP: usize = 256;
/// Items a UI read copies per lock before calling its closure outside the lock.
pub const READ_BATCH: usize = 8;
/// History slots a paged read looks at per lock.
pub const SCAN_CHUNK: usize = 64;
/// Newest history entries checked for a peer's retry of a direct message already shown.
pub const DEDUP_SCAN: usize = 32;
/// Received packets the packet log keeps; the oldest goes first.
pub const PACKET_LOG: usize = 64;
/// Bytes of a sender key shown in hex when no contact has it.
const KEY_HEX: usize = 4;

/// The platform's System info read (see [`PlatformFacts::system`]). A function pointer, so it
/// can sit in the `Copy` facts; two reads are equal when they are the same function.
#[derive(Clone, Copy)]
pub struct SystemRead(pub fn() -> SystemInfo);

impl PartialEq for SystemRead {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::fn_addr_eq(self.0, other.0)
    }
}

impl Eq for SystemRead {}

impl core::fmt::Debug for SystemRead {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SystemRead(..)")
    }
}

/// What the platform knows that the role does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformFacts {
    /// Firmware version.
    pub firmware: &'static str,
    /// Build id.
    pub build: &'static str,
    /// Battery reading, when the board has one.
    pub battery: Option<Battery>,
    /// The GPS receiver, when the board has one ([`gps_status`]).
    pub gps: Option<GpsStatus>,
    /// Bluetooth state. A `None` PIN is filled from the node's stored PIN when one is set.
    pub ble: BleInfo,
    /// The radio state; `None`: derived from the transmit gate (open: `Ok`, closed: `TxOff`).
    pub radio_state: Option<RadioState>,
    /// Reads the platform's System info (memory, slot, reset reason). The bridge calls it on the
    /// mesh task, outside its lock, at most every [`SYSTEM_PERIOD_MS`], and serves the last
    /// reading as [`UiNode::system_info`]. `None`: the platform has no such app.
    pub system: Option<SystemRead>,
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
    /// The whole public key.
    #[cfg(feature = "apps")]
    key: [u8; 32],
}

/// A channel as copied from the role's table.
struct CChannel {
    idx: u8,
    name: Name,
    kind: ChannelKind,
    /// [`embermesh::ui_tap::channel_tag`]. Never shown or logged.
    tag: [u8; 32],
}

impl CChannel {
    /// The start of the tag, enough to tell the few channels of a slot apart.
    fn short_tag(&self) -> u32 {
        let [a, b, c, d, ..] = self.tag;
        u32::from_le_bytes([a, b, c, d])
    }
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
        /// [`CChannel::tag`] of the channel it was written to.
        tag: [u8; 32],
    },
    Advert {
        flood: bool,
    },
    /// Flood the packet of channel message `id` again, byte for byte.
    Resend {
        id: MsgId,
        hash: [u8; 8],
    },
    /// Trace the path to the sender of message `id`.
    Trace {
        id: MsgId,
        to: [u8; 6],
    },
    /// A `Dm` or `Channel` whose message an app on the card proposed. Never queued:
    /// [`State::next_command`] makes it, from what the history holds about the message.
    #[cfg(feature = "apps")]
    Bound {
        id: MsgId,
        to: embermesh::ui_tap::UiBound,
        attempt: u8,
        ts: Option<u32>,
    },
}

/// The trace the user asked for on a message (one at a time).
struct TraceSlot {
    id: MsgId,
    /// The tag it was sent with (0 until the role has sent it).
    tag: u32,
    state: TraceState,
    /// When to give up waiting (ms clock).
    deadline: u32,
}

#[derive(Clone, Copy)]
enum TraceState {
    /// Asked for; the role has not sent it yet.
    Queued,
    /// Sent; no answer yet.
    Waiting,
    TimedOut,
    /// The role could not send it.
    Failed,
    Done(TapTrace),
}

/// How long past the estimated round trip a trace is waited for, in ms.
const TRACE_SLACK_MS: u32 = 2000;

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
    /// Repeaters heard re-transmitting our recent flooded sends.
    repeats: repeats::Repeats,
    /// The trace asked for last.
    trace: Option<TraceSlot>,
    /// Sends waiting for their ACK, with the deadline (ms).
    inflight: heapless::Vec<(MsgId, u32), INFLIGHT_CAP>,
    events: heapless::Deque<NodeEvent, EVENTS_CAP>,
    /// Moves each time an event is queued (the exchange signals on it).
    events_pushed: u32,
    revs: Revisions,
    /// The last status (`unread_total` is filled when read).
    status: Option<NodeStatus>,
    last_status_ms: Option<u32>,
    /// The last System info reading and when it was taken (ms).
    system: Option<SystemInfo>,
    last_system_ms: Option<u32>,
    /// The wall clock at the last exchange (contact ages are counted from it).
    rtc_now: u32,
    /// Bytes of the node name as sent in front of a channel message.
    own_name_len: usize,
    /// The ms clock at the last exchange and the uptime counted so far (the ms clock wraps).
    last_ms: Option<u32>,
    uptime_ms: u64,
    /// The packet log: a ring of up to [`PACKET_LOG`] packets in memory reserved up front.
    pkts: Vec<PacketInfo>,
    /// Index of the newest packet in `pkts`.
    pkt_newest: usize,
    /// Journal records for the card (feature `sd`).
    #[cfg(any(test, feature = "sd"))]
    journal: sd::Journal,
    /// What the screen may edit, from the role's facts (`None`: nothing, or not read yet).
    limits: Option<SettingsLimits>,
    /// A settings change waiting for the next exchange (one at a time).
    setting: Option<SettingsCommand>,
    /// Every generic setting as last read from the role, by [`em_ui::model::SettingId`].
    settings: Vec<settings::Slot>,
    /// Moves whenever a generic setting (or its pending value) changed.
    settings_rev: u32,
    /// A generic settings change waiting for the next exchange (shares the one-at-a-time rule
    /// with `setting`).
    pref_job: Option<settings::Job>,
    /// The result of the last generic change, until the UI takes it.
    pref_result: Option<em_ui::model::SettingResult>,
}

fn bump(r: &mut u32) {
    *r = r.wrapping_add(1);
}

impl State {
    fn try_new(cap: usize) -> Option<Self> {
        let hist = History::try_new_at(cap, history::LIVE_BASE)?;
        let mut convs = Vec::new();
        convs.try_reserve_exact(CONVS_CAP).ok()?;
        let mut pkts = Vec::new();
        pkts.try_reserve_exact(PACKET_LOG).ok()?;
        let mut slots = Vec::new();
        slots.try_reserve_exact(settings::SETTINGS).ok()?;
        slots.resize(settings::SETTINGS, settings::Slot::new());
        Some(Self {
            hist,
            convs,
            contacts: Vec::new(),
            channels: Vec::new(),
            tables_gen: None,
            pending: heapless::Deque::new(),
            repeats: repeats::Repeats::new(),
            trace: None,
            inflight: heapless::Vec::new(),
            events: heapless::Deque::new(),
            events_pushed: 0,
            revs: Revisions::default(),
            status: None,
            last_status_ms: None,
            system: None,
            last_system_ms: None,
            rtc_now: 0,
            own_name_len: 0,
            last_ms: None,
            uptime_ms: 0,
            pkts,
            pkt_newest: 0,
            #[cfg(any(test, feature = "sd"))]
            journal: sd::Journal::try_new()?,
            limits: None,
            setting: None,
            settings: slots,
            settings_rev: 0,
            pref_job: None,
            pref_result: None,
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

    /// [`CChannel::short_tag`] of the channel that `conv` is now.
    fn conv_chan(&self, conv: ConvId) -> Option<u32> {
        match conv {
            ConvId::Channel(i) => self.channel(i).map(CChannel::short_tag),
            ConvId::Dm(_) => None,
        }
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
                Pending::Dm { id, .. }
                | Pending::Channel { id, .. }
                | Pending::Resend { id, .. }
                | Pending::Trace { id, .. } => *id != old,
                #[cfg(feature = "apps")]
                Pending::Bound { id, .. } => *id != old,
                Pending::Advert { .. } => true,
            });
            self.repeats.forget(old);
            if self.trace.as_ref().is_some_and(|t| t.id == old) {
                self.trace = None;
            }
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
        self.put_delivery(id, d, false);
    }

    /// [`Self::set_delivery`]; with `force`, a message already acked may move too (the user
    /// asked to send it again, and its new attempt gets its own ACK).
    fn put_delivery(&mut self, id: MsgId, d: Delivery, force: bool) {
        if let Some(e) = self.hist.get_mut(id)
            && e.delivery != Some(d)
            && (force || e.delivery != Some(Delivery::Acked))
        {
            e.delivery = Some(d);
            bump(&mut self.revs.messages);
            self.event(NodeEvent::Delivery { id, state: d });
            #[cfg(any(test, feature = "sd"))]
            self.journal_delivery(id);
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
        if let Some(e) = self.hist.get_mut(id) {
            let n = m.path.len().min(TAP_PATH);
            let mut bytes = [0u8; TAP_PATH];
            bytes[..n].copy_from_slice(&m.path[..n]);
            e.rx = Some(history::RxPath {
                path_len: m.path_len,
                n: n as u8, // at most TAP_PATH (16)
                bytes,
                rssi_dbm: m.rssi_dbm,
            });
        }
        #[cfg(any(test, feature = "sd"))]
        self.journal_msg(id);
        self.touch(conv, id, m.sender_ts, true);
        self.event(NodeEvent::NewMessage { conv, id });
    }

    /// A received packet from the tap: into the packet log, its sender named from the
    /// contact copy. Writes only into memory reserved up front (it runs under the lock).
    ///
    /// The sender is never shown as a plain contact name: the tap records a packet before it is
    /// verified, and a one-byte hash is shared by many keys, so anyone can make a packet look
    /// like it came from a contact. A match shows as a guess beside the bytes the packet carries,
    /// e.g. `b0 (Bob?)` for a hash or `c1c2c3c4 (Bob?)` for an advert's key.
    fn on_packet(&mut self, p: &TapPacket) {
        let from = match p.from {
            TapPktFrom::Unknown => Name::new(),
            TapPktFrom::Key(k) => {
                let hex = convert::hex_name(&k[..KEY_HEX]);
                match self.contact(&k) {
                    Some(c) => convert::guessed_name(&hex, &c.name),
                    None => hex,
                }
            }
            TapPktFrom::Hash(h) => {
                // A one-byte hash names a contact only when exactly one has it.
                let hex = convert::hex_name(&[h]);
                let mut it = self.contacts.iter().filter(|c| c.prefix[0] == h);
                match (it.next(), it.next()) {
                    (Some(c), None) => convert::guessed_name(&hex, &c.name),
                    _ => hex,
                }
            }
        };
        let info = PacketInfo {
            time: p.time,
            kind: PacketKind::from_payload_type(p.payload_type),
            from,
            hops: p.hops,
            snr_x4: Some(p.snr_x4),
            rssi_dbm: Some(p.rssi_dbm),
        };
        if self.pkts.len() < self.pkts.capacity().min(PACKET_LOG) {
            self.pkts.push(info);
            self.pkt_newest = self.pkts.len() - 1;
        } else if !self.pkts.is_empty() {
            self.pkt_newest = (self.pkt_newest + 1) % self.pkts.len();
            self.pkts[self.pkt_newest] = info;
        }
        bump(&mut self.revs.packets);
    }

    /// The `i`-th newest packet of the log (`i < pkts.len()`).
    fn packet(&self, i: usize) -> &PacketInfo {
        let n = self.pkts.len();
        &self.pkts[(self.pkt_newest + n - i) % n]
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
                Pending::Advert { .. } | Pending::Resend { .. } | Pending::Trace { .. } => {
                    return Some((p, 0));
                }
                #[cfg(feature = "apps")]
                Pending::Bound { id, .. } => id,
            };
            // Gone from the history (evicted): nothing to send.
            let Some(e) = self.hist.get(id) else { continue };
            // A late ACK of the previous attempt arrived while the retry waited: it was
            // delivered, so the retry is not sent.
            if e.delivery == Some(Delivery::Acked) {
                continue;
            }
            #[cfg(feature = "apps")]
            let Some(p) = p.bind(e) else {
                self.set_delivery(id, Delivery::Failed);
                continue;
            };
            // Another channel took the slot while it waited: it was not written to that one.
            if let Pending::Channel { idx, tag, .. } = p
                && self.channel(idx).is_none_or(|c| c.tag != tag)
            {
                self.set_delivery(id, Delivery::Failed);
                continue;
            }
            let t = e.text().as_bytes();
            let n = t.len().min(MAX_TEXT_LEN);
            buf[..n].copy_from_slice(&t[..n]);
            return Some((p, n));
        }
    }

    /// A direct message went out (again): it carries `ts` and `ack`, and fails if no ACK has come
    /// by `deadline` (ms). The ACK of the attempt before stays valid for a late answer.
    fn track_dm(&mut self, id: MsgId, ts: u32, attempt: u8, ack: u32, flood: bool, deadline: u32) {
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
        let _ = self.inflight.push((id, deadline));
        self.set_delivery(id, Delivery::Sent);
    }

    /// A message the phone app sent through the node, from the tap: the same history entry a
    /// message typed here gets (a DM waits for its ACK in the in-flight table, so the ACK or the
    /// timeout settles it), marked as sent from the phone. The app's retry of a DM (same
    /// timestamp and text) adds no entry: it registers its new ACK with the first one.
    fn on_sent(&mut self, m: &TapSent<'_>, now: u32) {
        let (conv, dm) = match m.to {
            TapFrom::Contact(p) => (ConvId::Dm(p), true),
            TapFrom::Channel(i) => (ConvId::Channel(i), false),
        };
        let mut text: heapless::String<TEXT_MAX> = convert::lossy(convert::c_str(m.text));
        if text.is_empty() {
            return;
        }
        if let Some(id) = self.hist.find_app_send(conv, m.ts, &text, DEDUP_SCAN) {
            text.zeroize();
            self.note_sent_hash(id, m.hash);
            // A channel send has no ACK to follow; a delivered message stays delivered.
            if dm
                && m.ack != 0
                && self
                    .hist
                    .get(id)
                    .is_some_and(|e| e.delivery != Some(Delivery::Acked))
            {
                let deadline = now.wrapping_add(m.timeout_ms);
                self.track_dm(id, m.ts, m.attempt, m.ack, m.flood, deadline);
            }
            return;
        }
        let id = self.store(NewEntry {
            conv,
            outgoing: true,
            sender: Name::new(),
            time: m.ts,
            text: &text,
            delivery: Some(Delivery::Sent),
            route: em_ui::model::Route::Unknown,
            snr_x4: None,
        });
        text.zeroize();
        let chan = self.conv_chan(conv).unwrap_or(0);
        if let Some(e) = self.hist.get_mut(id) {
            e.chan = chan;
            e.via_app = true;
            e.ts_known = true;
            e.attempt = m.attempt;
            e.sent_as_flood = dm && m.flood;
        }
        self.note_sent_hash(id, m.hash);
        if dm && m.ack != 0 {
            self.track_dm(
                id,
                m.ts,
                m.attempt,
                m.ack,
                m.flood,
                now.wrapping_add(m.timeout_ms),
            );
        }
        #[cfg(any(test, feature = "sd"))]
        self.journal_msg(id);
        self.touch(conv, id, m.ts, false);
        self.event(NodeEvent::NewMessage { conv, id });
    }

    /// Message `id` went out as the flooded packet `hash` (all zero: not flooded): counts its
    /// repeats from now on, and remembers the hash for a resend.
    fn note_sent_hash(&mut self, id: MsgId, hash: [u8; 8]) {
        if let Some(e) = self.hist.get_mut(id) {
            e.sent_hash = hash;
        }
        if hash == [0; 8] {
            self.repeats.forget(id);
        } else {
            self.repeats.track(id, hash);
        }
    }

    /// A copy of one of our flooded sends came back through a repeater.
    fn on_heard(&mut self, h: &TapHeard) {
        if let Some(id) = self.repeats.heard(h) {
            self.event(NodeEvent::Detail { id });
        }
    }

    /// The answer to the trace we sent came back.
    fn on_trace(&mut self, t: &TapTrace) {
        if let Some(slot) = self.trace.as_mut()
            && slot.tag == t.tag
            && matches!(slot.state, TraceState::Waiting)
        {
            slot.state = TraceState::Done(*t);
            let id = slot.id;
            self.event(NodeEvent::Detail { id });
        }
    }

    /// A hop's hash as the sheet shows it: the name of the one known contact whose key starts
    /// with it (repeaters first: a hop is a repeater), or flagged ambiguous when several do.
    #[inline(never)]
    fn hop(&self, hash: &[u8], snr_x4: Option<i8>) -> Hop {
        let size = hash.len().min(3);
        let mut h = [0u8; 3];
        h[..size].copy_from_slice(&hash[..size]);
        // One pass: how many contacts match, and the first; the same for repeaters alone.
        let (mut any, mut rep) = ((0usize, None), (0usize, None));
        for c in self.contacts.iter().filter(|c| c.key8[..size] == h[..size]) {
            any.0 += 1;
            any.1.get_or_insert(c);
            if c.kind == ContactKind::Repeater {
                rep.0 += 1;
                rep.1.get_or_insert(c);
            }
        }
        let (n, first) = if rep.0 > 0 { rep } else { any };
        let name = first.filter(|_| n == 1).map(|c| c.name.clone());
        Hop {
            hash: h,
            size: size as u8, // at most 3
            name,
            ambiguous: n > 1,
            snr_x4,
        }
    }

    /// What the message sheet shows beyond the message.
    fn detail(&self, id: MsgId) -> Option<MsgDetail> {
        let e = self.hist.get(id)?;
        let mut d = MsgDetail {
            hops: heapless::Vec::new(),
            hop_count: 0,
            rssi_dbm: None,
            repeats: heapless::Vec::new(),
            repeats_more: false,
            repeats_tracked: false,
            can_resend: false,
            trace: TraceView::Idle,
        };
        if e.outgoing {
            if let Some(slot) = self.repeats.get(id) {
                d.repeats_tracked = true;
                d.repeats_more = slot.more;
                for r in &slot.heard {
                    let _ = d
                        .repeats
                        .push(self.hop(&r.hop[..usize::from(r.size)], None));
                }
            }
            d.can_resend = match e.conv {
                ConvId::Channel(_) => d.repeats_tracked,
                ConvId::Dm(_) => e.ts_known,
            };
        } else if let Some(rx) = &e.rx {
            if rx.path_len != meshcore::chat::OUT_PATH_UNKNOWN {
                let size = usize::from(rx.path_len >> meshcore::consts::PATH_SIZE_SHIFT) + 1;
                d.hop_count = rx.path_len & meshcore::consts::PATH_COUNT_MASK;
                for h in rx.bytes[..usize::from(rx.n)].chunks_exact(size.min(3)) {
                    if d.hops.is_full() {
                        break;
                    }
                    let _ = d.hops.push(self.hop(h, None));
                }
            }
            d.rssi_dbm = Some(rx.rssi_dbm);
            if let Some(t) = self.trace.as_ref().filter(|t| t.id == id) {
                d.trace = match &t.state {
                    TraceState::Queued | TraceState::Waiting => TraceView::Waiting,
                    TraceState::TimedOut => TraceView::TimedOut,
                    TraceState::Failed => TraceView::Failed,
                    TraceState::Done(t) => self.trace_view(t),
                };
            }
        }
        Some(d)
    }

    /// A trace answer as hops with the SNR each heard the packet at, then this node: the SNR
    /// we heard the last transmission at.
    #[inline(never)]
    fn trace_view(&self, t: &TapTrace) -> TraceView {
        let size = usize::from(t.size).clamp(1, 3);
        let n = usize::from(t.hops).min(HOPS_MAX);
        let mut hops = heapless::Vec::new();
        for i in 0..n {
            let h = self.hop(&t.hashes[i * size..(i + 1) * size], Some(t.snrs[i]));
            let _ = hops.push(h);
        }
        let _ = hops.push(Hop {
            hash: [0; 3],
            size: 0,
            name: Some(convert::name(b"me")),
            ambiguous: false,
            snr_x4: Some(t.end_snr_x4),
        });
        TraceView::Done {
            hops: Box::new(hops),
            end_snr_x4: t.end_snr_x4,
        }
    }

    /// Records what the role did with a command.
    fn apply(&mut self, p: Pending, r: UiReply, now: u32) {
        // From here on it is a message like any other.
        #[cfg(feature = "apps")]
        let p = p.unbind();
        match (p, r) {
            (
                Pending::Dm { id, attempt, .. },
                UiReply::DmSent {
                    ts,
                    ack,
                    flood,
                    timeout_ms,
                    hash,
                },
            ) => {
                if self
                    .hist
                    .get(id)
                    .is_some_and(|e| e.delivery == Some(Delivery::Acked))
                {
                    return;
                }
                self.track_dm(id, ts, attempt, ack, flood, now.wrapping_add(timeout_ms));
                self.note_sent_hash(id, hash);
            }
            (Pending::Channel { id, .. }, UiReply::ChannelSent { ts, hash }) => {
                if let Some(e) = self.hist.get_mut(id) {
                    e.time = ts;
                    e.ts_known = true;
                }
                self.note_sent_hash(id, hash);
                // A channel message ends at Sent: nobody acknowledges it.
                self.set_delivery(id, Delivery::Sent);
            }
            (Pending::Dm { id, .. } | Pending::Channel { id, .. }, _) => {
                self.set_delivery(id, Delivery::Failed);
            }
            #[cfg(feature = "apps")]
            (Pending::Bound { id, .. }, _) => self.set_delivery(id, Delivery::Failed),
            // The same packet went out again: nothing about the message changes.
            (Pending::Resend { .. }, _) => {}
            (Pending::Trace { id, .. }, UiReply::TraceSent { tag, timeout_ms }) => {
                let now = self.last_ms.unwrap_or(0);
                self.trace = Some(TraceSlot {
                    id,
                    tag,
                    state: TraceState::Waiting,
                    deadline: now.wrapping_add(timeout_ms).wrapping_add(TRACE_SLACK_MS),
                });
                self.event(NodeEvent::Detail { id });
            }
            (Pending::Trace { id, .. }, _) => {
                if let Some(t) = self.trace.as_mut().filter(|t| t.id == id) {
                    t.state = TraceState::Failed;
                }
                self.event(NodeEvent::Detail { id });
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

    /// Sends whose ACK did not come in time fail, and a trace nobody answered times out.
    fn expire(&mut self, now: u32) {
        if let Some(t) = self.trace.as_mut()
            && matches!(t.state, TraceState::Waiting)
            && (now.wrapping_sub(t.deadline) as i32) >= 0
        {
            t.state = TraceState::TimedOut;
            let id = t.id;
            self.event(NodeEvent::Detail { id });
        }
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
        UiRefusal::NoPath => SendError::NoPath,
    }
}

/// The receiver as the screen shows it, from `available` (a module answered, or was not
/// switched on yet: [`GpsLink::available`](embermesh::gps::GpsLink::available)) and the GPS
/// snapshot. The position is only there after a real fix (a receiver reports 0, 0 before one).
/// `pos_at_ms` is when the position was measured ([`crate::gps::UiSnapshot`]); it is kept only
/// with a position. The time, not an age: an age would change the status every second.
pub fn gps_status(
    available: bool,
    s: &embermesh::gps::GpsState,
    pos_at_ms: Option<u32>,
) -> GpsStatus {
    let known = s.lat_e6 != 0 || s.lon_e6 != 0;
    GpsStatus {
        found: available,
        on: available && s.on,
        fix: s.fix,
        sats: s.sats,
        position_e6: known.then_some((s.lat_e6, s.lon_e6)),
        alt_m: known.then_some(s.alt_cm / 100),
        pos_at_ms: pos_at_ms.filter(|_| known),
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
        gps: None,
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
        gps: pf.gps,
        radio: RadioInfo {
            state: pf.radio_state.unwrap_or(derived),
            freq_khz: nf.freq_khz,
            bw_hz: nf.bw_hz,
            sf: nf.sf,
            cr: nf.cr,
            tx_dbm: nf.tx_dbm,
            preset: em_ui::presets::label(&RadioParams {
                freq_khz: nf.freq_khz,
                bw_hz: nf.bw_hz,
                sf: nf.sf,
                cr: nf.cr,
            }),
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
    /// The card side (feature `sd`): status, commands, passphrase and snapshot hand-offs.
    #[cfg(any(test, feature = "sd"))]
    sd: Mutex<Cs, RefCell<sd::SdSmall>>,
    /// Wakes the storage task.
    #[cfg(any(test, feature = "sd"))]
    sd_wake: Signal<Cs, ()>,
    /// The brightness preview, % (0: none).
    preview: core::sync::atomic::AtomicU8,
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
            #[cfg(any(test, feature = "sd"))]
            sd: Mutex::new(RefCell::new(sd::SdSmall::new())),
            #[cfg(any(test, feature = "sd"))]
            sd_wake: Signal::new(),
            preview: core::sync::atomic::AtomicU8::new(0),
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

    /// Whether an exchange has built the node status: before that a [`UiHandle`] reads an empty
    /// "starting" node (no name, no version), which a UI should not show as the node.
    pub fn is_ready(&self) -> bool {
        self.state.lock(|c| {
            c.try_borrow()
                .is_ok_and(|g| g.as_ref().is_some_and(|s| s.status.is_some()))
        })
    }

    /// Once per mesh iteration, on the mesh task: allocates the state on the first call, copies
    /// the tables again when the role's table counter moved, drains the tap into the history,
    /// runs the queued commands (then wakes the mesh task so their packets go out), fails sends
    /// whose ACK is overdue and refreshes the status at most every [`STATUS_PERIOD_MS`], or at
    /// once when the platform's battery reading changed (the mesh task may sleep for seconds
    /// after this pass, and the platform wakes it only once for a change).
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
                (s.revs, s.events_pushed, s.tables_gen, s.settings_rev)
            })
        });
        let Some((revs0, events0, gen0, settings0)) = start else {
            // No history: still empty the tap so no text waits in it.
            role.ui_drain(&mut Discard);
            return;
        };

        let table_gen = role.ui_tables_gen();
        if gen0 != Some(table_gen) {
            self.copy_tables(role, table_gen);
        }

        #[cfg(any(test, feature = "sd"))]
        let new_identity = self.sd_identity(role);

        role.ui_drain(&mut Sink(self));

        #[cfg(any(test, feature = "sd"))]
        if new_identity {
            self.with(State::journal_from_here);
        }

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
                Pending::Resend { hash, .. } => UiCommand::Resend { hash },
                Pending::Trace { to, .. } => UiCommand::Trace { to },
                #[cfg(feature = "apps")]
                Pending::Bound {
                    to, attempt, ts, ..
                } => UiCommand::SendBound {
                    to,
                    attempt,
                    ts,
                    text,
                },
            };
            let r = role.ui_command(&cmd, sys);
            buf.zeroize();
            let now = sys.env.ms.millis();
            self.with(|s| s.apply(p, r, now));
            ran = true;
        }
        if let Some(cmd) = self.with(|s| s.setting.take()).flatten() {
            let r = run_setting(role, sys, &cmd);
            self.with(|s| {
                s.event(NodeEvent::Settings(r));
                // Show the new value at once, not at the next periodic refresh.
                s.last_status_ms = None;
            });
            ran = true;
        }
        ran |= self.run_pref_job(role, sys);
        if ran {
            // The packets are queued in the role (and a setting's save or restart waits there);
            // its next step does them.
            self.mesh.raise(MeshEvent::TIMER);
        }

        let due = self
            .with(|s| {
                s.expire(now);
                s.last_status_ms
                    .is_none_or(|t| now.wrapping_sub(t) >= STATUS_PERIOD_MS)
                    || s.status
                        .as_ref()
                        .is_some_and(|st| st.battery != facts.battery)
                    // The GPS switch and the receiver's answer are read by apps (`location.get`):
                    // a switch-off shows at once, not at the next period.
                    || s.status.as_ref().is_some_and(|st| {
                        let switch = |g: &Option<GpsStatus>| g.map(|g| (g.found, g.on));
                        switch(&st.gps) != switch(&facts.gps)
                    })
            })
            .unwrap_or(false);
        if due {
            let mut nf = NodeFacts::default();
            role.ui_facts(&mut nf, rtc);
            let tx_open = sys.radio.tx_gate().is_open();
            let name_len = convert::c_str(&nf.name).len();
            self.with(|s| {
                let limits = nf.settings.then_some(SettingsLimits {
                    tx_min_dbm: nf.tx_min_dbm,
                    tx_max_dbm: nf.tx_max_dbm,
                });
                if s.limits != limits {
                    s.limits = limits;
                    bump(&mut s.revs.status);
                }
                let up = u32::try_from(s.uptime_ms / 1000).unwrap_or(u32::MAX);
                let st = build_status(&nf, facts, rtc, tx_open, up);
                s.last_status_ms = Some(now);
                s.own_name_len = name_len;
                if s.status.as_ref() != Some(&st) {
                    s.status = Some(st);
                    bump(&mut s.revs.status);
                }
            });
            self.refresh_settings(role, sys);
        }
        self.refresh_system(now, facts);

        #[cfg(any(test, feature = "sd"))]
        self.sd_exchange(role, now);

        let moved = self
            .with(|s| s.revs != revs0 || s.events_pushed != events0 || s.settings_rev != settings0)
            .unwrap_or(false);
        if moved {
            self.changed.signal(());
        }
    }

    /// Takes a new System info reading when the last is [`SYSTEM_PERIOD_MS`] old. The platform's
    /// read runs outside the lock; installing it under the lock only moves the value in.
    fn refresh_system(&self, now: u32, facts: &PlatformFacts) {
        let Some(read) = facts.system else {
            return;
        };
        let due = self
            .with(|s| {
                s.last_system_ms
                    .is_none_or(|t| now.wrapping_sub(t) >= SYSTEM_PERIOD_MS)
            })
            .unwrap_or(false);
        if due {
            let info = (read.0)();
            self.with(|s| {
                s.system = Some(info);
                s.last_system_ms = Some(now);
            });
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
                #[cfg(feature = "apps")]
                key: c.id.pub_key,
            });
        });
        if !ok {
            ::log::warn!("ui: no memory for the contact list");
        }
        small_sort::sort_by_key(&mut contacts, |c| core::cmp::Reverse(c.lastmod));
        let mut channels: Vec<CChannel> = Vec::new();
        role.ui_for_each_channel(&mut |i, d| {
            if channels.try_reserve(1).is_ok() {
                channels.push(CChannel {
                    idx: i,
                    name: convert::name(&d.name),
                    kind: convert::channel_kind(d),
                    tag: embermesh::ui_tap::channel_tag(d),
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

/// Hands a settings change to the role (outside the bridge's lock) and turns its reply into the
/// UI's result.
fn run_setting(
    role: &mut dyn UiRole,
    sys: &mut Sys<'_>,
    cmd: &SettingsCommand,
) -> Result<SettingsOutcome, SettingsError> {
    let setting = match cmd {
        SettingsCommand::SetName(n) => UiSetting::Name(n.as_bytes()),
        SettingsCommand::SetRadio(r) => UiSetting::Radio {
            freq_khz: r.freq_khz,
            bw_hz: r.bw_hz,
            sf: r.sf,
            cr: r.cr,
        },
        SettingsCommand::SetTxPower(d) => UiSetting::TxPower(*d),
        SettingsCommand::Restart => UiSetting::Restart,
    };
    match role.ui_setting(&setting, sys) {
        UiSettingReply::Saved => Ok(SettingsOutcome::Saved),
        UiSettingReply::RestartNeeded => Ok(SettingsOutcome::RestartNeeded),
        UiSettingReply::Restarting => Ok(SettingsOutcome::Restarting),
        UiSettingReply::Refused => Err(SettingsError::Refused),
        UiSettingReply::Unsupported => Err(SettingsError::Unavailable),
    }
}

/// Feeds the tap into the history, one short lock per entry.
struct Sink<'a>(&'a UiBridge);

impl TapSink for Sink<'_> {
    fn message(&mut self, m: &TapMsg<'_>) {
        self.0.with(|s| s.on_message(m));
    }
    fn sent(&mut self, m: &TapSent<'_>) {
        self.0.with(|s| {
            let now = s.last_ms.unwrap_or(0);
            s.on_sent(m, now);
        });
    }
    fn acked(&mut self, ack: u32, _rtt_ms: u32) {
        self.0.with(|s| s.on_ack(ack));
    }
    fn dropped(&mut self, n: u16) {
        ::log::warn!("ui: {n} tap entries lost (ring full)");
    }
    fn packet(&mut self, p: &TapPacket) {
        self.0.with(|s| s.on_packet(p));
    }
    fn heard(&mut self, h: &TapHeard) {
        self.0.with(|s| s.on_heard(h));
    }
    fn trace(&mut self, t: &TapTrace) {
        self.0.with(|s| s.on_trace(t));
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

    /// Sends direct message `id` again: the same timestamp, the next attempt. `any_state`: also
    /// one that was sent or delivered (the "Resend" action); otherwise only a failed one (the
    /// "Retry" action).
    fn retry_dm(&self, id: MsgId, any_state: bool) -> Result<(), SendError> {
        let r = self
            .0
            .with(|s| {
                let e = s.hist.get(id).ok_or(SendError::NotFound)?;
                let ConvId::Dm(to) = e.conv else {
                    return Err(SendError::NotFound);
                };
                let may = if any_state {
                    e.delivery.is_some_and(|d| d != Delivery::Sending)
                } else {
                    e.delivery == Some(Delivery::Failed)
                };
                if !e.outgoing || !may {
                    return Err(SendError::NotFound);
                }
                // Proposed by an app before a restart: who the owner confirmed is not known any
                // more.
                #[cfg(feature = "apps")]
                if e.card_app == card_apps::CardApp::Lost {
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
                s.put_delivery(id, Delivery::Sending, any_state);
                Ok(())
            })
            .unwrap_or(Err(SendError::Busy));
        if r.is_ok() {
            self.0.mesh.raise(MeshEvent::TIMER);
        }
        r
    }

    /// Stores `text` as a message to `conv` and queues it for the mesh task. `bind`: an app on the
    /// card proposed it, and it may go to this confirmed recipient only.
    fn queue_send(
        &self,
        conv: ConvId,
        text: &str,
        #[cfg(feature = "apps")] bind: Option<[u8; 32]>,
    ) -> Result<MsgId, SendError> {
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
                        let c = s.channel(i).ok_or(SendError::NotFound)?;
                        Pending::Channel {
                            id: MsgId(0),
                            idx: i,
                            tag: c.tag,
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
                let chan = s.conv_chan(conv).unwrap_or(0);
                if let Some(e) = s.hist.get_mut(id) {
                    e.chan = chan;
                    #[cfg(feature = "apps")]
                    if let Some(b) = bind {
                        e.card_app = card_apps::CardApp::Bound(b);
                    }
                }
                #[cfg(any(test, feature = "sd"))]
                s.journal_msg(id);
                let pending = match pending {
                    Pending::Dm {
                        to, attempt, ts, ..
                    } => Pending::Dm {
                        id,
                        to,
                        attempt,
                        ts,
                    },
                    Pending::Channel { idx, tag, .. } => Pending::Channel { id, idx, tag },
                    other => other,
                };
                s.queue(pending)?;
                s.touch(conv, id, time, false);
                Ok(id)
            })
            .unwrap_or(Err(SendError::Busy));
        if r.is_ok() {
            self.0.mesh.raise(MeshEvent::TIMER);
            #[cfg(any(test, feature = "sd"))]
            self.0.sd_poke();
        }
        r
    }
}

impl UiNode for UiHandle {
    fn revisions(&self) -> Revisions {
        let r = self.0.with(|s| s.revs).unwrap_or_default();
        #[cfg(any(test, feature = "sd"))]
        let r = Revisions {
            storage: self.0.sd_rev(),
            ..r
        };
        r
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
                    tag: ch.short_tag(),
                    name: ch.name.clone(),
                    kind: ch.kind,
                    unread: conv.map_or(0, |c| c.unread),
                    last_time: conv.map(|c| c.last_time),
                }
            },
            f,
        );
    }

    fn for_each_packet(&self, max: usize, f: &mut dyn FnMut(&PacketInfo)) {
        self.batched(|s| s.pkts.len().min(max), |s, i| s.packet(i).clone(), f);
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
                    let chan = s.conv_chan(conv);
                    s.hist
                        .copy_forward(conv, chan, &mut cur, end, &mut buf, SCAN_CHUNK)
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
            .with(|s| s.hist.get(id).map(|e| e.to_message(s.conv_chan(e.conv))))
            .flatten()
    }

    fn max_text_bytes(&self, conv: ConvId) -> usize {
        self.0.with(|s| s.max_text(conv)).unwrap_or(0)
    }

    fn take_event(&mut self) -> Option<NodeEvent> {
        self.0.with(|s| s.events.pop_front()).flatten()
    }

    #[cfg(not(feature = "apps"))]
    fn send_text(&mut self, conv: ConvId, text: &str) -> Result<MsgId, SendError> {
        self.queue_send(conv, text)
    }

    #[cfg(feature = "apps")]
    fn send_text(&mut self, conv: ConvId, text: &str) -> Result<MsgId, SendError> {
        self.queue_send(conv, text, None)
    }

    fn retry(&mut self, id: MsgId) -> Result<(), SendError> {
        self.retry_dm(id, false)
    }

    fn resend(&mut self, id: MsgId) -> Result<(), SendError> {
        let dm = self.0.with(|s| {
            let e = s.hist.get(id).ok_or(SendError::NotFound)?;
            if !e.outgoing {
                return Err(SendError::NotFound);
            }
            Ok(matches!(e.conv, ConvId::Dm(_)))
        });
        match dm.unwrap_or(Err(SendError::Busy))? {
            // A direct message goes the standard retry way: same timestamp, next attempt.
            true => self.retry_dm(id, true),
            false => {
                let r = self
                    .0
                    .with(|s| {
                        let e = s.hist.get(id).ok_or(SendError::NotFound)?;
                        let hash = e.sent_hash;
                        // An app's message that never went out: "too old" would point the owner
                        // to sending it as new, to whatever channel the slot holds now.
                        #[cfg(feature = "apps")]
                        if hash == [0; 8] && e.card_app != card_apps::CardApp::No {
                            return Err(SendError::NotFound);
                        }
                        // Not flooded by this node, or no longer remembered by the role.
                        if hash == [0; 8] || s.repeats.get(id).is_none() {
                            return Err(SendError::Expired);
                        }
                        if s.status.as_ref().map(|st| st.radio.state) == Some(RadioState::TxOff) {
                            return Err(SendError::TxOff);
                        }
                        s.queue(Pending::Resend { id, hash })
                    })
                    .unwrap_or(Err(SendError::Busy));
                if r.is_ok() {
                    self.0.mesh.raise(MeshEvent::TIMER);
                }
                r
            }
        }
    }

    fn trace(&mut self, id: MsgId) -> Result<(), SendError> {
        let r =
            self.0
                .with(|s| {
                    let e = s.hist.get(id).ok_or(SendError::NotFound)?;
                    let ConvId::Dm(to) = e.conv else {
                        return Err(SendError::NotFound);
                    };
                    if e.outgoing {
                        return Err(SendError::NotFound);
                    }
                    let c = s.contact(&to).ok_or(SendError::NotFound)?;
                    // A trace follows the path we have to the contact: with none, or with none
                    // between (direct), there is nothing to trace.
                    if !matches!(c.path, PathInfo::Hops(n) if n > 0) {
                        return Err(SendError::NoPath);
                    }
                    if s.status.as_ref().map(|st| st.radio.state) == Some(RadioState::TxOff) {
                        return Err(SendError::TxOff);
                    }
                    if s.trace.as_ref().is_some_and(|t| {
                        matches!(t.state, TraceState::Queued | TraceState::Waiting)
                    }) {
                        return Err(SendError::Busy);
                    }
                    s.queue(Pending::Trace { id, to })?;
                    s.trace = Some(TraceSlot {
                        id,
                        tag: 0,
                        state: TraceState::Queued,
                        deadline: 0,
                    });
                    Ok(())
                })
                .unwrap_or(Err(SendError::Busy));
        if r.is_ok() {
            self.0.mesh.raise(MeshEvent::TIMER);
        }
        r
    }

    fn message_detail(&self, id: MsgId) -> Option<MsgDetail> {
        self.0.with(|s| s.detail(id)).flatten()
    }

    fn mark_read(&mut self, conv: ConvId) {
        let _read = self.0.with(|s| {
            if let Some(c) = s.convs.iter_mut().find(|c| c.id == conv)
                && c.unread != 0
            {
                c.unread = 0;
                let _last = c.last;
                bump(&mut s.revs.convs);
                bump(&mut s.revs.status);
                if matches!(conv, ConvId::Channel(_)) {
                    bump(&mut s.revs.channels);
                }
                #[cfg(any(test, feature = "sd"))]
                s.journal_read(conv, _last);
                return true;
            }
            false
        });
        #[cfg(any(test, feature = "sd"))]
        if _read == Some(true) {
            self.0.sd_poke();
        }
    }

    fn system_info(&self) -> Option<SystemInfo> {
        self.0.with(|s| s.system.clone()).flatten()
    }

    #[cfg(any(test, feature = "sd"))]
    fn storage(&self) -> em_ui::model::StorageStatus {
        self.0.sd_status()
    }

    #[cfg(any(test, feature = "sd"))]
    fn storage_command(
        &mut self,
        cmd: em_ui::model::StorageCommand,
    ) -> Result<(), em_ui::model::StorageError> {
        self.0.sd_command(cmd)
    }

    #[cfg(any(test, feature = "sd"))]
    fn take_backup_passphrase(&mut self, out: &mut em_ui::model::Passphrase) -> bool {
        self.0.sd_take_passphrase(out)
    }

    #[cfg(any(test, feature = "sd"))]
    fn take_folder(&mut self) -> Option<em_ui::model::FolderList> {
        self.0.sd_take_folder()
    }

    fn settings_limits(&self) -> Option<SettingsLimits> {
        self.0.with(|s| s.limits).flatten()
    }

    /// Queues the change for the mesh task. Refused at once when the node offers no editing
    /// (or has not reported yet) or another change is still waiting.
    fn settings_command(&mut self, cmd: &SettingsCommand) -> Result<(), SettingsError> {
        let r = self
            .0
            .with(|s| {
                if s.limits.is_none() {
                    return Err(SettingsError::Unavailable);
                }
                if s.setting.is_some() || s.pref_job.is_some() {
                    return Err(SettingsError::Busy);
                }
                s.setting = Some(cmd.clone());
                Ok(())
            })
            .unwrap_or(Err(SettingsError::Unavailable));
        if r.is_ok() {
            self.0.mesh.raise(MeshEvent::TIMER);
        }
        r
    }

    fn setting(&self, id: SettingId) -> Option<SettingState> {
        self.0.with(|s| s.setting_state(id)).flatten()
    }

    /// Checked against the descriptor at once; then queued for the mesh task.
    fn setting_set(&mut self, id: SettingId, value: &SettingValue) -> Result<(), SetError> {
        self.queue_pref(settings::Job::Set(id, value.clone()))
    }

    fn setting_list_add(&mut self, id: SettingId, key: KeyPrefix) -> Result<(), SetError> {
        self.queue_pref(settings::Job::List(id, key, true))
    }

    fn setting_list_remove(&mut self, id: SettingId, key: KeyPrefix) -> Result<(), SetError> {
        self.queue_pref(settings::Job::List(id, key, false))
    }

    fn take_setting_result(&mut self) -> Option<SettingResult> {
        self.0.with(|s| s.pref_result.take()).flatten()
    }

    fn settings_rev(&self) -> u32 {
        self.0.with(|s| s.settings_rev).unwrap_or(0)
    }

    fn restart_pending(&self) -> bool {
        self.0.with(|s| s.restart_pending()).unwrap_or(false)
    }

    fn display_prefs(&self) -> DisplayPrefs {
        self.0.display_prefs()
    }

    fn preview_brightness(&mut self, pct: Option<u8>) {
        self.0.set_preview(pct);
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

    #[cfg(feature = "apps")]
    fn send_target(&self, conv: ConvId) -> Option<SendTarget> {
        self.0.with(|s| s.send_target(conv)).flatten()
    }

    #[cfg(feature = "apps")]
    fn send_bound(&mut self, to: &SendTarget, text: &str) -> Result<MsgId, SendError> {
        self.queue_bound(to, text)
    }

    #[cfg(feature = "apps")]
    fn message_range(&self) -> Option<(MsgId, MsgId)> {
        self.0.with(|s| s.hist.range()).flatten()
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
    use embermesh::ui_tap::{
        TapHeard, TapOrigin, TapRing, TapTrace, UiPref, UiPrefRead, UiPrefReply, UiPrefVal,
    };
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
        /// Contacts snapshots handed to `ui_overflow_restore`.
        restored: Vec<Vec<u8>>,
        /// Moves with the identity.
        identity: u32,
        /// How often the overflow was forgotten.
        forgot: u32,
        /// How often it was turned off.
        held: u32,
        /// The contacts that there is memory for.
        overflow_room: usize,
        /// The overflow setting.
        overflow_on: bool,
        /// The role takes settings from the screen.
        settings_on: bool,
        /// What `ui_setting` answers.
        setting_reply: UiSettingReply,
        /// The settings it was given, as text.
        settings_ran: Vec<String>,
        /// The radio the facts report: (kHz, Hz, sf, cr).
        radio: (u32, u32, u8, u8),
        /// The generic settings the role reports.
        prefs: std::collections::HashMap<UiPref, UiPrefRead>,
        /// What `ui_pref_set` / `ui_pref_list` answer.
        pref_reply: UiPrefReply,
        /// The generic changes it was given, as text.
        prefs_ran: Vec<String>,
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
                restored: Vec::new(),
                identity: 0,
                forgot: 0,
                held: 0,
                overflow_room: usize::MAX,
                overflow_on: false,
                settings_on: false,
                setting_reply: UiSettingReply::Saved,
                settings_ran: Vec::new(),
                radio: (869_618, 0, 0, 0),
                prefs: std::collections::HashMap::new(),
                pref_reply: UiPrefReply::Saved,
                prefs_ran: Vec::new(),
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
                UiCommand::Resend { hash } => self.ran.push(("resend", 0, None, hash.to_vec())),
                UiCommand::Trace { to } => self.ran.push(("trace", 0, None, to.to_vec())),
                #[cfg(feature = "apps")]
                UiCommand::SendBound {
                    attempt, ts, text, ..
                } => self.ran.push(("bound", attempt, ts, text.to_vec())),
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
        fn ui_pref_get(&mut self, p: UiPref, _sys: &mut Sys<'_>) -> Option<UiPrefRead> {
            self.prefs.get(&p).cloned()
        }
        fn ui_pref_set(&mut self, p: UiPref, v: &UiPrefVal, _sys: &mut Sys<'_>) -> UiPrefReply {
            self.prefs_ran.push(std::format!("{p:?} {v:?}"));
            if matches!(
                self.pref_reply,
                UiPrefReply::Saved | UiPrefReply::RestartNeeded
            ) && let Some(r) = self.prefs.get_mut(&p)
            {
                r.value = v.clone();
            }
            self.pref_reply.clone()
        }
        fn ui_pref_list(
            &mut self,
            p: UiPref,
            key: &[u8; 8],
            add: bool,
            _sys: &mut Sys<'_>,
        ) -> UiPrefReply {
            self.prefs_ran.push(std::format!("{p:?} {key:?} {add}"));
            self.pref_reply.clone()
        }
        fn ui_setting(&mut self, s: &UiSetting<'_>, _sys: &mut Sys<'_>) -> UiSettingReply {
            self.settings_ran.push(std::format!("{s:?}"));
            self.setting_reply
        }
        fn ui_facts(&mut self, out: &mut NodeFacts, _rtc_now: u32) {
            out.name[..self.name.len()].copy_from_slice(self.name);
            (out.freq_khz, out.bw_hz, out.sf, out.cr) = self.radio;
            out.settings = self.settings_on;
            out.tx_min_dbm = -9;
            out.tx_max_dbm = 22;
            out.clock_valid = true;
            out.contacts = self.contacts.len() as u16;
        }
        fn sd_root_key(&self) -> zeroize::Zeroizing<[u8; 32]> {
            zeroize::Zeroizing::new([0x5D; 32])
        }
        fn sd_identity_gen(&self) -> u32 {
            self.identity
        }
        fn ui_overflow_hold(&mut self) {
            self.held += 1;
        }
        fn ui_overflow_forget(&mut self) {
            self.forgot += 1;
            self.table_gen += 1;
        }
        fn ui_overflow_restore(&mut self, records: &[u8]) -> Option<usize> {
            self.restored.push(records.to_vec());
            self.table_gen += 1;
            let n = records.len() / embermesh::ui_tap::CONTACT_RECORD_SIZE;
            (n <= self.overflow_room).then_some(n)
        }
        fn ui_overflow_active(&self) -> bool {
            !self.restored.is_empty() && self.overflow_on
        }
        fn ui_overflow_enabled(&self) -> bool {
            self.overflow_on
        }
        fn ui_set_overflow(&mut self, on: bool) {
            self.overflow_on = on;
        }
    }

    const FACTS: PlatformFacts = PlatformFacts {
        firmware: "fw",
        build: "b",
        battery: None,
        gps: None,
        ble: BleInfo {
            enabled: true,
            connected: false,
            bonded: None,
            pin: None,
        },
        radio_state: None,
        system: None,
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
            let mut t = Self::without_a_history(cap);
            t.x();
            t
        }

        /// Before the first exchange, which is also how it is while there is no memory for the history.
        fn without_a_history(cap: usize) -> Self {
            let mesh: &'static MeshSignals = Box::leak(Box::new(MeshSignals::new()));
            let bridge: &'static UiBridge = Box::leak(Box::new(UiBridge::with_capacity(mesh, cap)));
            let mut rig = Rig::new();
            rig.rtc = embermesh::testkit::ManualRtc(RTC);
            rig.radio.gate = TxGate::Open;
            Self {
                bridge,
                ui: bridge.handle(),
                role: Fake::new(),
                rig,
                t: 0,
                revs: Vec::new(),
            }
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

        /// A DM the phone app sent through the node (the role tapped it).
        fn app_dm(&mut self, ts: u32, attempt: u8, ack: u32, timeout_ms: u32, text: &[u8]) {
            self.role.tap.push_sent(&TapSent {
                to: TapFrom::Contact(BOB),
                origin: TapOrigin::App,
                ts,
                attempt,
                ack,
                timeout_ms,
                flood: false,
                hash: [0; 8],
                text,
            });
        }

        /// A channel message the phone app sent through the node.
        fn app_ch(&mut self, ts: u32, text: &[u8]) {
            self.role.tap.push_sent(&TapSent {
                to: TapFrom::Channel(0),
                origin: TapOrigin::App,
                ts,
                attempt: 0,
                ack: 0,
                timeout_ms: 0,
                flood: false,
                hash: [0; 8],
                text,
            });
        }

        /// (conversation, unread) of each conversation, newest activity first.
        fn conv_list(&self) -> Vec<(ConvId, u16)> {
            let mut v = Vec::new();
            self.ui
                .for_each_conversation(&mut |c| v.push((c.id, c.unread)));
            v
        }

        /// The messages of `conv`, oldest first.
        fn msgs(&self, conv: ConvId) -> Vec<Message> {
            let mut v = Vec::new();
            self.ui.messages(conv, None, 50, &mut |m| v.push(m.clone()));
            v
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
            hash: [0; 8],
        }
    }

    #[test]
    fn gps_status_shows_a_position_only_after_a_fix() {
        use embermesh::gps::GpsState;
        // Never switched on yet: found (no probe ran), off, nothing known.
        let g = gps_status(true, &GpsState::default(), Some(5));
        assert_eq!(
            g,
            GpsStatus {
                found: true,
                ..GpsStatus::default()
            }
        );
        // Searching: satellites but no fix, the receiver's 0, 0 is not a position.
        let s = GpsState {
            on: true,
            sats: 3,
            alt_cm: 999,
            ..GpsState::default()
        };
        let g = gps_status(true, &s, Some(5));
        assert!(g.on && !g.fix && g.sats == 3);
        assert_eq!((g.position_e6, g.alt_m, g.pos_at_ms), (None, None, None));
        // A fix: position and altitude in metres (truncated).
        let s = GpsState {
            on: true,
            fix: true,
            sats: 9,
            lat_e6: -33_854_667,
            lon_e6: 151_209_300,
            alt_cm: 1_299,
            utc: 7,
        };
        let g = gps_status(true, &s, Some(4_000_000_000));
        assert_eq!(g.position_e6, Some((-33_854_667, 151_209_300)));
        assert_eq!(g.alt_m, Some(12));
        assert_eq!(g.pos_at_ms, Some(4_000_000_000), "the time goes with it");
        assert_eq!(gps_status(true, &s, None).pos_at_ms, None);
        // On the equator or the prime meridian a position is still a position.
        let g = gps_status(true, &GpsState { lat_e6: 0, ..s }, Some(1));
        assert_eq!(g.position_e6, Some((0, 151_209_300)));
        // No module answered: not found, and never "on", whatever the switch says.
        let g = gps_status(false, &s, Some(1));
        assert!(!g.found && !g.on);
        // The platform facts carry the position; their Debug does not print it.
        let facts = PlatformFacts {
            gps: Some(gps_status(true, &s, Some(987_654))),
            ..FACTS
        };
        let d = alloc::format!("{facts:?}");
        assert!(
            d.contains("position: <set>")
                && !d.contains("33854667")
                && !d.contains("151209300")
                && !d.contains("987654"),
            "{d}"
        );
    }

    #[test]
    fn a_changed_battery_reading_shows_without_waiting_for_the_status_period() {
        use em_ui::model::{Battery, BatterySource};
        let mut t = T::new();
        let battery = |source| {
            Some(Battery {
                mv: 4_100,
                percent: 90,
                charging: None,
                source,
            })
        };
        let mut step = |at: u32, uptime: u32, source: Option<BatterySource>| {
            t.rig.clock.set(at);
            let facts = PlatformFacts {
                battery: source.and_then(battery),
                ..FACTS
            };
            t.bridge.exchange(&mut t.role, &mut t.rig.sys(), &facts);
            let st = t.ui.status();
            assert_eq!(st.battery, facts.battery, "at {at}");
            assert_eq!(st.uptime_s, uptime, "at {at}");
        };
        // Right after a refresh, each change shows at once, also to no battery.
        step(STATUS_PERIOD_MS, 1, Some(BatterySource::External));
        step(STATUS_PERIOD_MS + 1, 1, Some(BatterySource::Settling));
        step(STATUS_PERIOD_MS + 2, 1, None);
        step(STATUS_PERIOD_MS * 2 - 1, 1, Some(BatterySource::Cell));
        // The refresh for the change restarted the period; the same reading does not refresh.
        step(STATUS_PERIOD_MS * 3 - 2, 1, Some(BatterySource::Cell));
        step(STATUS_PERIOD_MS * 3 - 1, 2, Some(BatterySource::Cell));
    }

    #[test]
    fn the_status_carries_the_platform_gps_and_moves_when_it_changes() {
        let mut t = T::new();
        assert_eq!(t.ui.status().gps, None);
        let gps = GpsStatus {
            found: true,
            on: true,
            sats: 4,
            ..GpsStatus::default()
        };
        let facts = PlatformFacts {
            gps: Some(gps),
            ..FACTS
        };
        let rev = t.ui.revisions().status;
        t.t += STATUS_PERIOD_MS;
        t.rig.clock.set(t.t);
        let mut sys = t.rig.sys();
        t.bridge.exchange(&mut t.role, &mut sys, &facts);
        assert_eq!(t.ui.status().gps, Some(gps));
        assert!(t.ui.revisions().status > rev);
    }

    #[test]
    fn a_gps_switched_off_shows_in_the_status_at_once() {
        let mut t = T::new();
        let on = GpsStatus {
            found: true,
            on: true,
            fix: true,
            sats: 7,
            ..GpsStatus::default()
        };
        let exchange = |t: &mut T, gps: GpsStatus, dt: u32| {
            let facts = PlatformFacts {
                gps: Some(gps),
                ..FACTS
            };
            t.t += dt;
            t.rig.clock.set(t.t);
            let mut sys = t.rig.sys();
            t.bridge.exchange(&mut t.role, &mut sys, &facts);
            t.ui.status().gps
        };
        assert_eq!(exchange(&mut t, on, STATUS_PERIOD_MS), Some(on));
        // Less than a second later: the switch is seen in the same exchange.
        let off = GpsStatus { on: false, ..on };
        assert_eq!(exchange(&mut t, off, 10), Some(off));
        // And back on, as well as a receiver that stops answering.
        assert_eq!(exchange(&mut t, on, 10), Some(on));
        let gone = GpsStatus { found: false, ..on };
        assert_eq!(exchange(&mut t, gone, 10), Some(gone));
        // Anything else waits for the period: a new satellite count is not worth a refresh.
        let more = GpsStatus { sats: 8, ..gone };
        assert_eq!(exchange(&mut t, more, 10), Some(gone));
        assert_eq!(exchange(&mut t, more, STATUS_PERIOD_MS), Some(more));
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
        assert!(!b.is_ready(), "no status before the first exchange");
        ui.for_each_packet(64, &mut |_| n += 1);
        assert_eq!(n, 0);
    }

    fn tap_pkt(t: u8, from: TapPktFrom, hops: u8) -> TapPacket {
        TapPacket {
            payload_type: t,
            from,
            hops,
            snr_x4: -6,
            rssi_dbm: -97,
            time: Some(RTC - 3),
        }
    }

    fn packets(t: &T, max: usize) -> Vec<PacketInfo> {
        let mut v = Vec::new();
        t.ui.for_each_packet(max, &mut |p| v.push(p.clone()));
        v
    }

    #[test]
    fn packet_log_names_senders_and_keeps_the_newest_first() {
        let mut t = T::new();
        assert!(t.bridge.is_ready());
        assert!(packets(&t, 64).is_empty());
        let rev0 = t.ui.revisions().packets;
        let mut stranger = [0xC1, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6];
        t.role
            .tap
            .push_packet(tap_pkt(0x04, TapPktFrom::Key(BOB), 0));
        t.role
            .tap
            .push_packet(tap_pkt(0x04, TapPktFrom::Key(stranger), 2));
        t.role
            .tap
            .push_packet(tap_pkt(0x02, TapPktFrom::Hash(BOB[0]), 1));
        t.role
            .tap
            .push_packet(tap_pkt(0x02, TapPktFrom::Hash(0x7A), 1));
        let mut no_clock = tap_pkt(0x05, TapPktFrom::Unknown, 3);
        no_clock.time = None;
        t.role.tap.push_packet(no_clock);
        t.x();
        assert_eq!(t.ui.revisions().packets, rev0.wrapping_add(5));
        let v = packets(&t, 64);
        let from: Vec<&str> = v.iter().map(|p| p.from.as_str()).collect();
        assert_eq!(
            from,
            ["", "7a", "b0 (Bob?)", "c1c2c3c4", "b0010203 (Bob?)"],
            "newest first; a match is only a guess"
        );
        assert_eq!(v[0].kind, PacketKind::GroupText);
        assert_eq!((v[0].time, v[0].hops), (None, 3));
        assert_eq!(v[1].kind, PacketKind::Text);
        assert_eq!(v[4].kind, PacketKind::Advert);
        assert_eq!(
            (v[4].snr_x4, v[4].rssi_dbm, v[4].time),
            (Some(-6), Some(-97), Some(RTC - 3))
        );
        // `max` bounds the read.
        assert_eq!(packets(&t, 2).len(), 2);
        assert!(packets(&t, 0).is_empty());
        // A hash two contacts share names neither.
        let mut key = [0u8; 32];
        key[0] = BOB[0];
        key[1] = 0x99;
        let mut twin = ContactInfo::new(Identity::new(key));
        twin.name[..4].copy_from_slice(b"Twin");
        t.role.contacts.push(twin);
        t.role.table_gen += 1;
        t.role
            .tap
            .push_packet(tap_pkt(0x00, TapPktFrom::Hash(BOB[0]), 0));
        t.x();
        assert_eq!(packets(&t, 1)[0].from.as_str(), "b0");
        assert_eq!(packets(&t, 1)[0].kind, PacketKind::Request);
        // Past the cap the oldest go; the newest stays first.
        for i in 0..(PACKET_LOG as u8 + 10) {
            stranger[0] = i;
            t.role
                .tap
                .push_packet(tap_pkt(0x04, TapPktFrom::Key(stranger), i % 8));
            if i % 7 == 0 {
                t.x();
            }
        }
        t.x();
        let v = packets(&t, usize::MAX);
        assert_eq!(v.len(), PACKET_LOG);
        let last = PACKET_LOG as u8 + 9;
        assert_eq!(v[0].from.as_str(), std::format!("{last:02x}c2c3c4"));
        let oldest = last - PACKET_LOG as u8 + 1;
        assert_eq!(
            v[PACKET_LOG - 1].from.as_str(),
            std::format!("{oldest:02x}c2c3c4")
        );
        t.assert_monotonic();
    }

    #[test]
    fn packet_log_is_dropped_while_the_bridge_has_no_state() {
        // A history too large to allocate: the tap is still emptied, nothing is kept.
        let mesh: &'static MeshSignals = Box::leak(Box::new(MeshSignals::new()));
        let b: &'static UiBridge =
            Box::leak(Box::new(UiBridge::with_capacity(mesh, usize::MAX / 2)));
        let mut role = Fake::new();
        role.tap.push_packet(tap_pkt(0x04, TapPktFrom::Key(BOB), 0));
        let mut rig = Rig::new();
        b.exchange(&mut role, &mut rig.sys(), &FACTS);
        assert!(role.tap.is_empty(), "the tap was emptied");
        let mut n = 0;
        b.handle().for_each_packet(64, &mut |_| n += 1);
        assert_eq!(n, 0);
        assert!(!b.is_ready());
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
    fn an_app_dm_is_one_outgoing_entry_that_its_ack_delivers() {
        let mut t = T::new();
        t.events();
        t.app_dm(RTC + 3, 0, 42, 5000, b"typed on the phone");
        t.x();
        let ms = t.msgs(ConvId::Dm(BOB));
        assert_eq!(ms.len(), 1);
        let (m, id) = (&ms[0], ms[0].id);
        assert!(m.outgoing && m.via_app && m.sender.is_empty());
        assert_eq!(m.text.as_str(), "typed on the phone");
        assert_eq!((m.time, m.delivery), (RTC + 3, Some(Delivery::Sent)));
        assert_eq!(
            t.events(),
            [NodeEvent::NewMessage {
                conv: ConvId::Dm(BOB),
                id
            }]
        );
        // The device ran no command: the phone already sent it.
        assert!(t.role.ran.is_empty());
        // Our own message is not unread, and the conversation moved to the top.
        assert_eq!(t.conv_list(), [(ConvId::Dm(BOB), 0)]);
        let mut preview = None;
        t.ui.for_each_conversation(&mut |c| preview = Some((c.preview.clone(), c.preview_from_me)));
        assert_eq!(
            preview,
            Some(("typed on the phone".try_into().expect("fits"), true))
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
        assert_eq!(t.msgs(ConvId::Dm(BOB)).len(), 1);
        t.assert_monotonic();
    }

    #[test]
    fn an_app_dm_without_an_ack_fails_at_the_timeout() {
        let mut t = T::new();
        t.t = 100;
        t.x();
        t.app_dm(RTC + 3, 0, 42, 3000, b"ping");
        t.x();
        let id = t.msgs(ConvId::Dm(BOB))[0].id;
        t.t += 2999;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Sent));
        t.t += 1;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
        // An ACK of something else changes nothing.
        t.role.tap.push_ack(7, 1);
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
    }

    #[test]
    fn an_app_retry_adds_no_entry_and_registers_its_new_ack() {
        let mut t = T::new();
        t.app_dm(RTC + 3, 0, 42, 3000, b"again");
        t.x();
        let id = t.msgs(ConvId::Dm(BOB))[0].id;
        t.t += 3000;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
        t.events();
        // The app retries: same timestamp, next attempt, a new ACK hash.
        t.app_dm(RTC + 3, 1, 43, 3000, b"again");
        t.x();
        let ms = t.msgs(ConvId::Dm(BOB));
        assert_eq!(ms.len(), 1, "one entry for both attempts");
        assert_eq!(t.delivery(id), Some(Delivery::Sent), "in flight again");
        assert_eq!(
            t.events(),
            [NodeEvent::Delivery {
                id,
                state: Delivery::Sent
            }]
        );
        // The retry's own timeout runs from the retry.
        t.t += 2999;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Sent));
        // The new ACK delivers it, and so would a late one of the first attempt.
        t.role.tap.push_ack(43, 100);
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
        t.role.tap.push_ack(42, 100);
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
        // A retry after the delivery changes nothing, and no entry appears.
        t.events();
        t.app_dm(RTC + 3, 2, 44, 3000, b"again");
        t.x();
        t.t += 10_000;
        t.x();
        assert_eq!(t.msgs(ConvId::Dm(BOB)).len(), 1);
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
        assert!(t.events().is_empty());
        t.assert_monotonic();
    }

    #[test]
    fn an_app_retry_with_the_first_ack_late_still_matches() {
        let mut t = T::new();
        t.app_dm(RTC + 3, 0, 42, 3000, b"x");
        t.app_dm(RTC + 3, 1, 43, 3000, b"x");
        t.x();
        let id = t.msgs(ConvId::Dm(BOB))[0].id;
        assert_eq!(t.msgs(ConvId::Dm(BOB)).len(), 1);
        t.role.tap.push_ack(42, 100);
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
    }

    #[test]
    fn app_sends_with_another_timestamp_or_text_are_separate_entries() {
        let mut t = T::new();
        t.app_dm(RTC + 3, 0, 42, 3000, b"one");
        t.app_dm(RTC + 4, 0, 43, 3000, b"one");
        t.app_dm(RTC + 4, 0, 44, 3000, b"two");
        t.x();
        let ms = t.msgs(ConvId::Dm(BOB));
        let texts: Vec<_> = ms.iter().map(|m| (m.time, m.text.as_str())).collect();
        assert_eq!(
            texts,
            [(RTC + 3, "one"), (RTC + 4, "one"), (RTC + 4, "two")]
        );
        // Each ACK finds its own.
        t.role.tap.push_ack(44, 1);
        t.x();
        let d: Vec<_> = t.msgs(ConvId::Dm(BOB)).iter().map(|m| m.delivery).collect();
        assert_eq!(
            d,
            [
                Some(Delivery::Sent),
                Some(Delivery::Sent),
                Some(Delivery::Acked)
            ]
        );
    }

    #[test]
    fn an_app_channel_send_is_one_entry_that_stays_sent() {
        let mut t = T::new();
        t.app_ch(RTC + 5, b"hello channel");
        t.x();
        let ms = t.msgs(ConvId::Channel(0));
        assert_eq!(ms.len(), 1);
        let m = &ms[0];
        assert!(m.outgoing && m.via_app && m.sender.is_empty() && !m.sent_as_flood);
        assert_eq!((m.text.as_str(), m.time), ("hello channel", RTC + 5));
        assert_eq!(m.delivery, Some(Delivery::Sent));
        // Nobody acknowledges a channel message: no timeout, no failure.
        t.t += 100_000;
        t.x();
        assert_eq!(t.delivery(m.id), Some(Delivery::Sent));
        // The same message again (same timestamp and text) is not a second entry.
        t.app_ch(RTC + 5, b"hello channel");
        t.x();
        assert_eq!(t.msgs(ConvId::Channel(0)).len(), 1);
        assert_eq!(t.conv_list(), [(ConvId::Channel(0), 0)]);
    }

    #[test]
    fn an_empty_app_send_adds_nothing() {
        let mut t = T::new();
        t.app_ch(RTC, b"");
        t.app_dm(RTC, 0, 1, 1000, b"\0junk");
        t.x();
        assert!(t.msgs(ConvId::Channel(0)).is_empty());
        assert!(t.msgs(ConvId::Dm(BOB)).is_empty());
        assert!(t.conv_list().is_empty());
    }

    #[test]
    fn a_message_typed_on_the_device_is_not_marked_as_from_the_phone() {
        let mut t = T::new();
        let id =
            t.ui.send_text(ConvId::Dm(BOB), "typed here")
                .expect("queued");
        t.role.replies.push_back(sent(42, RTC + 1, 5000));
        t.x();
        assert!(!t.ui.message(id).expect("stored").via_app);
        // And an app retry with the same timestamp and text does not merge into it.
        t.app_dm(RTC + 1, 1, 50, 5000, b"typed here");
        t.x();
        assert_eq!(t.msgs(ConvId::Dm(BOB)).len(), 2);
    }

    #[test]
    fn app_sends_are_not_kept_while_the_bridge_has_no_state() {
        let mesh: &'static MeshSignals = Box::leak(Box::new(MeshSignals::new()));
        let bridge: &'static UiBridge = Box::leak(Box::new(UiBridge::with_capacity(mesh, 0)));
        let mut role = Fake::new();
        role.tap.push_sent(&TapSent {
            to: TapFrom::Channel(0),
            origin: TapOrigin::App,
            ts: RTC,
            attempt: 0,
            ack: 0,
            timeout_ms: 0,
            flood: false,
            hash: [0; 8],
            text: b"x",
        });
        let mut rig = Rig::new();
        bridge.exchange(&mut role, &mut rig.sys(), &FACTS);
        assert!(role.tap.is_empty(), "the ring was emptied anyway");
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

    /// Another channel in the freed slot: the UI can tell, and a text that waited is not sent.
    #[test]
    fn a_channel_that_takes_a_slot_has_another_tag_and_gets_no_text_of_the_old_one() {
        let tag = |t: &T| {
            let mut v = None;
            t.ui.for_each_channel(&mut |c| v = (c.idx == 0).then_some(c.tag).or(v));
            v
        };
        let mut t = T::new();
        t.x();
        let public = tag(&t).expect("a channel");
        // The same channel, read again.
        t.role.table_gen += 1;
        t.x();
        assert_eq!(tag(&t), Some(public));
        let id = t.ui.send_text(ConvId::Channel(0), "y").expect("queued");
        t.role.channels[0].1.channel.secret[0] ^= 1;
        t.role.table_gen += 1;
        t.x();
        assert_ne!(tag(&t), Some(public), "the same name, another secret");
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
        assert!(t.role.ran.is_empty(), "nothing went out");
        // A text for the new channel does go out.
        let id = t.ui.send_text(ConvId::Channel(0), "z").expect("queued");
        t.role.replies.push_back(UiReply::ChannelSent {
            ts: RTC,
            hash: [1; 8],
        });
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Sent));
    }

    /// Our messages stay in the chat of a slot that another channel took: the UI is told which.
    #[test]
    fn a_message_tells_whether_its_channel_was_replaced() {
        let mut t = T::new();
        t.x();
        let other = |t: &T, id| {
            let one = t.ui.message(id).expect("held").other_channel;
            let mut listed = None;
            t.ui.messages(ConvId::Channel(0), None, 10, &mut |m| {
                listed = (m.id == id).then_some(m.other_channel).or(listed);
            });
            assert_eq!(listed, Some(one));
            one
        };
        let sent = channel_sent(&mut t, [9; 8]);
        assert!(!other(&t, sent));
        let waits = t.ui.send_text(ConvId::Channel(0), "y").expect("queued");
        // The phone app puts another channel in the slot.
        t.role.channels[0].1.channel.secret[0] ^= 1;
        t.role.table_gen += 1;
        t.x();
        assert_eq!(t.delivery(waits), Some(Delivery::Failed));
        assert!(other(&t, waits) && other(&t, sent));
        let new = channel_sent(&mut t, [8; 8]);
        assert!(!other(&t, new));
        // And the first one back.
        t.role.channels[0].1.channel.secret[0] ^= 1;
        t.role.table_gen += 1;
        t.x();
        assert!(!other(&t, waits) && !other(&t, sent) && other(&t, new));
        // An empty slot takes no text, so there is nothing to ask about.
        t.role.channels.clear();
        t.role.table_gen += 1;
        t.x();
        assert!(!other(&t, sent) && !other(&t, new));
    }

    #[test]
    fn channel_send_ends_at_sent() {
        let mut t = T::new();
        let id = t.ui.send_text(ConvId::Channel(0), "all").expect("queued");
        t.role.replies.push_back(UiReply::ChannelSent {
            ts: RTC + 9,
            hash: [0; 8],
        });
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
    fn settings_are_refused_until_the_role_offers_them() {
        let mut t = T::new();
        assert_eq!(t.ui.settings_limits(), None);
        assert_eq!(
            t.ui.settings_command(&SettingsCommand::Restart),
            Err(SettingsError::Unavailable)
        );
        t.role.settings_on = true;
        let before = t.ui.revisions().status;
        t.t += STATUS_PERIOD_MS;
        t.x();
        assert!(
            t.ui.revisions().status > before,
            "the UI re-reads the limits"
        );
        assert_eq!(
            t.ui.settings_limits(),
            Some(SettingsLimits {
                tx_min_dbm: -9,
                tx_max_dbm: 22
            })
        );
    }

    #[test]
    fn a_setting_runs_once_on_the_mesh_task_and_its_result_comes_back() {
        let mut t = T::new();
        t.role.settings_on = true;
        t.t += STATUS_PERIOD_MS;
        t.x();
        let _ = t.events();
        let mut name = Name::new();
        let _ = name.push_str("Trail");
        assert_eq!(
            t.ui.settings_command(&SettingsCommand::SetName(name.clone())),
            Ok(())
        );
        assert_eq!(
            t.ui.settings_command(&SettingsCommand::Restart),
            Err(SettingsError::Busy),
            "one at a time"
        );
        assert!(
            t.role.settings_ran.is_empty(),
            "nothing runs on the UI's side"
        );
        t.x();
        assert_eq!(t.role.settings_ran, ["Name([84, 114, 97, 105, 108])"]);
        assert_eq!(
            t.events(),
            [NodeEvent::Settings(Ok(SettingsOutcome::Saved))]
        );
        t.x();
        assert_eq!(t.role.settings_ran.len(), 1, "not run again");
        // Each reply maps to the UI's result.
        for (reply, want) in [
            (
                UiSettingReply::RestartNeeded,
                Ok(SettingsOutcome::RestartNeeded),
            ),
            (UiSettingReply::Restarting, Ok(SettingsOutcome::Restarting)),
            (UiSettingReply::Refused, Err(SettingsError::Refused)),
            (UiSettingReply::Unsupported, Err(SettingsError::Unavailable)),
        ] {
            t.role.setting_reply = reply;
            let r = RadioParams {
                freq_khz: 910_525,
                bw_hz: 62_500,
                sf: 7,
                cr: 5,
            };
            assert_eq!(t.ui.settings_command(&SettingsCommand::SetRadio(r)), Ok(()));
            t.x();
            assert_eq!(t.events(), [NodeEvent::Settings(want)]);
        }
        assert_eq!(
            t.role.settings_ran.last().map(String::as_str),
            Some("Radio { freq_khz: 910525, bw_hz: 62500, sf: 7, cr: 5 }")
        );
        t.role.setting_reply = UiSettingReply::RestartNeeded;
        assert_eq!(
            t.ui.settings_command(&SettingsCommand::SetTxPower(-9)),
            Ok(())
        );
        t.x();
        assert_eq!(
            t.role.settings_ran.last().map(String::as_str),
            Some("TxPower(-9)")
        );
    }

    #[test]
    fn the_status_names_the_preset() {
        let mut t = T::new();
        assert_eq!(
            t.ui.status().radio.preset,
            None,
            "no preset has these settings"
        );
        t.role.radio = (910_525, 62_500, 7, 5);
        t.t += STATUS_PERIOD_MS;
        t.x();
        assert_eq!(t.ui.status().radio.preset.as_deref(), Some("Canada / USA"));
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

    /// The card side of the bridge (`sd`).
    mod sd_bridge {
        use std::boxed::Box;
        use std::vec;
        use std::vec::Vec;

        use em_sdstore::{Conv as JConv, Delivery as JDelivery, LogRecord, RecordKind};
        use em_ui::model::{
            FileKind, FileRow, FolderError, FolderId, FolderList, FolderRows, NotReadable, Route,
            StorageCommand, StorageError, StorageJob, StorageState, StorageStatus,
        };

        use super::*;
        use crate::ui_bridge::history::LIVE_BASE;
        use crate::ui_bridge::sd::{OUTBOX_CAP, SNAPSHOT_DELAY_MS, SNAPSHOT_MIN_INTERVAL_MS};

        const NONCE: u32 = 0xA1B2_C3D4;
        const OLD: u32 = 0x1111_2222;

        /// A deterministic RNG for passphrases (not for keys).
        struct TestRng(u64);
        impl rand_core_010::TryRng for TestRng {
            type Error = core::convert::Infallible;
            fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
                self.try_next_u64().map(|v| (v >> 32) as u32)
            }
            fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                Ok(x)
            }
            fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
                for chunk in dst.chunks_mut(8) {
                    let v = self.try_next_u64()?.to_le_bytes();
                    chunk.copy_from_slice(&v[..chunk.len()]);
                }
                Ok(())
            }
        }
        impl rand_core_010::TryCryptoRng for TestRng {}

        fn status(state: StorageState) -> StorageStatus {
            StorageStatus {
                state,
                ..StorageStatus::default()
            }
        }

        fn ready(t: &T) -> SdShared {
            let s = SdShared::new(t.bridge);
            s.set_boot_nonce(NONCE);
            s.set_status(status(StorageState::Ready));
            s
        }

        fn take_all(s: &SdShared) -> Vec<LogRecord> {
            let mut v = Vec::new();
            loop {
                let mut b: heapless::Vec<LogRecord, 8> = heapless::Vec::new();
                if s.take_records(&mut b) == 0 {
                    return v;
                }
                v.extend(b);
            }
        }

        fn uid(nonce: u32, id: u32) -> u64 {
            (u64::from(nonce) << 32) | u64::from(id)
        }

        fn newest(t: &T, conv: ConvId) -> MsgId {
            let mut id = None;
            t.ui.messages(conv, None, 1, &mut |m| id = Some(m.id));
            id.expect("a message")
        }

        fn convs(t: &T) -> Vec<(ConvId, u16)> {
            let mut v = Vec::new();
            t.ui.for_each_conversation(&mut |c| v.push((c.id, c.unread)));
            v
        }

        #[test]
        fn without_a_card_nothing_is_journaled_and_commands_are_refused() {
            let mut t = T::new();
            let s = SdShared::new(t.bridge);
            t.rx_dm(b"hi");
            t.x();
            t.ui.send_text(ConvId::Dm(BOB), "yo").expect("queued");
            t.ui.mark_read(ConvId::Dm(BOB));
            t.x();
            assert_eq!(s.records_waiting(), 0);
            // Before the storage task's first report the card counts as being probed.
            assert_eq!(t.ui.storage().state, StorageState::Starting);
            assert_eq!(t.ui.revisions().storage, 0);
            assert_eq!(
                t.ui.storage_command(StorageCommand::UseCard),
                Err(StorageError::Unavailable)
            );
            let mut p = em_ui::model::Passphrase::new();
            assert!(!t.ui.take_backup_passphrase(&mut p));
            // The task's report of no card is what the UI then sees.
            s.set_status(StorageStatus::default());
            assert_eq!(t.ui.storage(), StorageStatus::default());
            // Without a restored contacts snapshot no snapshot is ever produced.
            t.role.table_gen += 1;
            for _ in 0..3 {
                t.t += SNAPSHOT_DELAY_MS;
                t.x();
            }
            assert!(s.take_snapshot().is_none());
            assert!(t.role.restored.is_empty());
            // The ids of this boot start at the live base.
            assert!(newest(&t, ConvId::Dm(BOB)).0 >= LIVE_BASE);
        }

        #[test]
        fn messages_deliveries_and_reads_are_journaled() {
            let mut t = T::new();
            let s = ready(&t);
            t.rx_dm(b"hi there");
            t.x();
            let rx = newest(&t, ConvId::Dm(BOB));
            let id = t.ui.send_text(ConvId::Dm(BOB), "hello").expect("queued");
            t.role.replies.push_back(sent(42, RTC + 1, 5000));
            t.x();
            t.role.tap.push_ack(42, 800);
            t.t += 1000;
            t.x();
            t.ui.mark_read(ConvId::Dm(BOB));
            let r = take_all(&s);
            assert_eq!(r.len(), 5, "{r:?}");
            let kinds: Vec<_> = r.iter().map(|x| (x.kind, x.outgoing, x.delivery)).collect();
            assert_eq!(
                kinds,
                [
                    (RecordKind::Msg, false, JDelivery::None),
                    (RecordKind::Msg, true, JDelivery::Sending),
                    (RecordKind::Delivery, true, JDelivery::Sent),
                    (RecordKind::Delivery, true, JDelivery::Acked),
                    (RecordKind::MarkRead, false, JDelivery::None),
                ]
            );
            assert_eq!(r[0].conv, JConv::Dm(BOB));
            assert_eq!(r[0].uid, uid(NONCE, rx.0));
            assert_eq!((r[0].time, r[0].route, r[0].snr_x4), (RTC - 5, 0xFE, 8));
            assert_eq!(
                (r[0].sender(), r[0].text()),
                (&b"Bob"[..], &b"hi there"[..])
            );
            assert_eq!((r[1].uid, r[1].text()), (uid(NONCE, id.0), &b"hello"[..]));
            assert!(r[2].sent_as_flood && r[2].uid == uid(NONCE, id.0));
            assert_eq!(r[3].uid, uid(NONCE, id.0));
            assert_eq!((r[4].conv, r[4].uid), (JConv::Dm(BOB), uid(NONCE, id.0)));
            assert_eq!(s.take_dropped(), 0);
            assert_eq!(s.records_waiting(), 0);
        }

        #[test]
        fn app_sends_are_journaled_like_device_sends_and_come_back_marked() {
            let mut t = T::new();
            let s = ready(&t);
            t.app_dm(RTC + 3, 0, 42, 5000, b"from the phone");
            t.app_ch(RTC + 4, b"to the channel");
            t.x();
            t.role.tap.push_ack(42, 800);
            t.t += 1000;
            t.x();
            let r = take_all(&s);
            let kinds: Vec<_> = r
                .iter()
                .map(|x| (x.kind, x.outgoing, x.via_app, x.delivery))
                .collect();
            assert_eq!(
                kinds,
                [
                    (RecordKind::Msg, true, true, JDelivery::Sent),
                    (RecordKind::Msg, true, true, JDelivery::Sent),
                    (RecordKind::Delivery, true, false, JDelivery::Acked),
                ]
            );
            assert_eq!((r[0].conv, r[0].time), (JConv::Dm(BOB), RTC + 3));
            assert_eq!(r[0].text(), b"from the phone");
            assert!(r[0].sender().is_empty());
            assert_eq!(r[1].conv, JConv::Channel(0));
            // The delivery record names the entry the message record made.
            assert_eq!(r[2].uid, r[0].uid);

            // Through the card's byte format and back into a new boot's history.
            let recs: Vec<LogRecord> = r
                .iter()
                .map(|x| LogRecord::from_bytes(&x.to_bytes()).expect("decodes"))
                .collect();
            assert!(recs[0].via_app && recs[1].via_app && !recs[2].via_app);
            let t2 = T::new();
            let s2 = ready(&t2);
            let mut newest_first = recs;
            newest_first.reverse();
            assert_eq!(s2.preload_older(&newest_first), 2);
            let dm = t2.msgs(ConvId::Dm(BOB));
            assert_eq!(dm.len(), 1);
            assert!(dm[0].outgoing && dm[0].via_app);
            assert_eq!(dm[0].text.as_str(), "from the phone");
            assert_eq!(dm[0].delivery, Some(Delivery::Acked));
            let ch = t2.msgs(ConvId::Channel(0));
            assert!(ch[0].outgoing && ch[0].via_app);
            // Our own messages are read.
            assert!(
                t2.conv_list().iter().all(|c| c.1 == 0),
                "{:?}",
                t2.conv_list()
            );
        }

        #[test]
        fn the_outbox_keeps_the_newest_and_follows_the_card_state() {
            let mut t = T::new();
            let s = ready(&t);
            let n = OUTBOX_CAP as u32 + 44;
            for i in 0..n {
                let text = std::format!("bob: m{i}");
                t.role.tap.push_msg(
                    TapFrom::Channel(0),
                    TXT_TYPE_PLAIN,
                    RTC + i,
                    2,
                    0,
                    text.as_bytes(),
                );
                if i % 8 == 7 {
                    t.x();
                }
            }
            t.x();
            assert_eq!(s.records_waiting(), OUTBOX_CAP);
            assert_eq!(s.take_dropped(), 44);
            assert_eq!(s.take_dropped(), 0, "reported once");
            // A lost card keeps what waits; no card forgets it and stops journaling.
            s.set_status(status(StorageState::Lost));
            assert_eq!(s.records_waiting(), OUTBOX_CAP);
            let mut b: heapless::Vec<LogRecord, 8> = heapless::Vec::new();
            assert_eq!(s.take_records(&mut b), 8);
            assert_eq!(b[0].text(), b"m44", "the oldest went first");
            s.set_status(status(StorageState::NotReadable(NotReadable::NotFat)));
            assert_eq!(s.records_waiting(), 0);
            t.rx_ch(b"bob: later");
            t.x();
            assert_eq!(s.records_waiting(), 0);
            // A card that may still be used journals.
            s.set_status(status(StorageState::NotReadable(NotReadable::RolledBack)));
            t.rx_dm(b"again");
            t.x();
            assert_eq!(s.records_waiting(), 1);
        }

        #[test]
        fn status_changes_move_the_revision_and_queue_an_event() {
            let mut t = T::new();
            let s = SdShared::new(t.bridge);
            t.events();
            s.set_status(status(StorageState::Starting));
            let r1 = t.ui.revisions().storage;
            assert!(r1 > 0);
            assert_eq!(t.events(), [NodeEvent::Storage]);
            s.set_status(status(StorageState::Starting));
            assert_eq!(t.ui.revisions().storage, r1, "no change, no move");
            assert!(t.events().is_empty());
            let st = StorageStatus {
                state: StorageState::Ready,
                total_mb: 30_000,
                free_mb: 29_000,
                ..StorageStatus::default()
            };
            s.set_status(st);
            assert_eq!(t.ui.storage(), st);
            assert_eq!(s.status(), st);
            assert!(t.ui.revisions().storage > r1);
            t.assert_monotonic();
        }

        #[test]
        fn status_before_the_first_exchange_is_kept() {
            let mesh: &'static MeshSignals = Box::leak(Box::new(MeshSignals::new()));
            let b: &'static UiBridge = Box::leak(Box::new(UiBridge::new(mesh)));
            let s = SdShared::new(b);
            s.set_boot_nonce(NONCE);
            s.set_status(status(StorageState::Ready));
            assert_eq!(b.handle().storage().state, StorageState::Ready);
            assert_eq!(s.preload_older(&[]), 0, "no history yet");
        }

        fn list(folder: Option<u32>, bytes: u32) -> FolderList {
            FolderList {
                folder: FolderId(folder),
                result: Ok(FolderRows {
                    rows: vec![FileRow {
                        name: "A.TXT".try_into().unwrap(),
                        kind: FileKind::File { bytes },
                        hidden: false,
                    }],
                    more: false,
                }),
            }
        }

        #[test]
        fn a_folder_is_listed_only_on_a_ready_card() {
            let mut t = T::new();
            let s = SdShared::new(t.bridge);
            let ask = StorageCommand::ListFolder(FolderId(None));
            assert_eq!(t.ui.storage_command(ask), Err(StorageError::Unavailable));
            let not = StorageState::NotReadable;
            for (state, want) in [
                (StorageState::NoCard, StorageError::Unavailable),
                (StorageState::Starting, StorageError::Unavailable),
                (StorageState::NeedsConsent, StorageError::Unavailable),
                (StorageState::Lost, StorageError::Unavailable),
                (StorageState::NotWritable, StorageError::Unavailable),
                (not(NotReadable::NotFat), StorageError::Unavailable),
                (not(NotReadable::RolledBack), StorageError::Unavailable),
                (
                    StorageState::Working {
                        what: StorageJob::Backup,
                        pct: 1,
                    },
                    StorageError::Busy,
                ),
            ] {
                s.set_status(status(state));
                assert_eq!(t.ui.storage_command(ask), Err(want), "{state:?}");
                assert!(!s.command_waiting());
            }
            s.set_status(status(StorageState::Ready));
            assert_eq!(t.ui.storage_command(ask), Ok(()));
            assert_eq!(s.take_command(), Some(ask));
        }

        #[test]
        fn a_newer_folder_request_replaces_a_waiting_one() {
            let mut t = T::new();
            let s = ready(&t);
            let ask = |c| StorageCommand::ListFolder(FolderId(c));
            let other = StorageCommand::DeleteOtherIds;
            assert_eq!(t.ui.storage_command(ask(None)), Ok(()));
            for _ in 0..3 {
                assert_eq!(t.ui.storage_command(other), Ok(()));
            }
            // The queue is full, but the request has its place in it.
            for c in 2..20 {
                assert_eq!(t.ui.storage_command(ask(Some(c))), Ok(()));
            }
            assert_eq!(s.take_command(), Some(ask(Some(19))));
            assert_eq!(s.take_command(), Some(other));
            assert_eq!(t.ui.storage_command(other), Ok(()));
            assert_eq!(t.ui.storage_command(other), Ok(()));
            assert_eq!(t.ui.storage_command(ask(None)), Err(StorageError::Busy));
            // One that waits does not outlive the card; the other commands do.
            while s.take_command().is_some() {}
            assert_eq!(t.ui.storage_command(other), Ok(()));
            assert_eq!(t.ui.storage_command(ask(None)), Ok(()));
            assert_eq!(t.ui.storage_command(StorageCommand::UseCard), Ok(()));
            s.set_status(status(StorageState::Lost));
            assert_eq!(s.take_command(), Some(other));
            assert_eq!(s.take_command(), Some(StorageCommand::UseCard));
            assert_eq!(s.take_command(), None);
        }

        #[test]
        fn a_folder_list_reaches_the_ui_once() {
            let mut t = T::new();
            let s = ready(&t);
            t.events();
            assert_eq!(t.ui.take_folder(), None);
            let r0 = t.ui.revisions().storage;
            s.put_folder(0, list(None, 1));
            s.put_folder(0, list(Some(7), 2));
            assert!(t.ui.revisions().storage > r0);
            assert_eq!(t.events(), [NodeEvent::Storage; 2]);
            assert_eq!(t.ui.take_folder(), Some(list(Some(7), 2)));
            assert_eq!(t.ui.take_folder(), None);
            // A new request drops a list that was not taken: it may be of another card.
            s.put_folder(0, list(None, 3));
            let ask = StorageCommand::ListFolder(FolderId(None));
            assert_eq!(t.ui.storage_command(ask), Ok(()));
            assert_eq!(t.ui.take_folder(), None);
        }

        #[test]
        fn a_scan_that_a_newer_request_passed_does_not_answer_it() {
            let mut t = T::new();
            let s = ready(&t);
            let ask = StorageCommand::ListFolder(FolderId(Some(7)));
            assert_eq!(t.ui.storage_command(ask), Ok(()));
            assert_eq!(s.take_command(), Some(ask));
            let old = s.folder_request();
            // The user opens the same folder again while that scan is still going on.
            assert_eq!(t.ui.storage_command(ask), Ok(()));
            let new = s.folder_request();
            assert_ne!(old, new);
            t.events();
            let r0 = t.ui.revisions().storage;
            s.put_folder(old, list(Some(7), 1));
            assert_eq!(
                t.ui.take_folder(),
                None,
                "rows of the older scan are dropped"
            );
            assert_eq!(t.ui.revisions().storage, r0, "and nothing is signalled");
            assert!(t.events().is_empty());
            // The scan of the newer request answers it.
            assert_eq!(s.take_command(), Some(ask));
            s.put_folder(s.folder_request(), list(Some(7), 2));
            assert_eq!(t.ui.take_folder(), Some(list(Some(7), 2)));
            // A refused request does not pass a running scan.
            let running = s.folder_request();
            s.set_status(status(StorageState::Lost));
            assert!(t.ui.storage_command(ask).is_err());
            assert_eq!(s.folder_request(), running);
        }

        #[test]
        fn a_list_of_the_card_becomes_one_of_the_ui() {
            use em_sdstore::browse::{DirKind, DirList, DirRow};
            let row = |name: &[u8; 12], kind, hidden| DirRow {
                name: *name,
                kind,
                hidden,
            };
            let l = folder_list(
                FolderId(Some(9)),
                Ok(DirList {
                    rows: vec![
                        row(b"APPS\0\0\0\0\0\0\0\0", DirKind::Folder(5), true),
                        row(b"UTILIT~1.LUA", DirKind::File { bytes: u32::MAX }, false),
                    ],
                    more: true,
                }),
            );
            assert_eq!(l.folder, FolderId(Some(9)));
            let rows = l.result.unwrap();
            assert!(rows.more);
            assert_eq!(
                rows.rows,
                [
                    FileRow {
                        name: "APPS".try_into().unwrap(),
                        kind: FileKind::Folder(FolderId(Some(5))),
                        hidden: true,
                    },
                    FileRow {
                        name: "UTILIT~1.LUA".try_into().unwrap(),
                        kind: FileKind::File { bytes: u32::MAX },
                        hidden: false,
                    },
                ]
            );
            for (e, want) in [
                (em_sdstore::SdError::Card, FolderError::Card),
                (em_sdstore::SdError::Fs, FolderError::Damaged),
            ] {
                let l = folder_list(FolderId(None), Err(e));
                assert_eq!(l.result, Err(want));
            }
        }

        #[test]
        fn commands_queue_in_order_and_busy_states_refuse() {
            let mut t = T::new();
            let s = ready(&t);
            let backup = StorageCommand::Backup {
                include_identity: false,
            };
            assert!(!s.command_waiting());
            for _ in 0..4 {
                assert_eq!(t.ui.storage_command(backup), Ok(()));
                assert!(s.command_waiting());
            }
            assert_eq!(
                t.ui.storage_command(StorageCommand::UseCard),
                Err(StorageError::Busy)
            );
            for _ in 0..4 {
                assert!(s.command_waiting());
                assert_eq!(s.take_command(), Some(backup));
            }
            assert!(!s.command_waiting());
            assert_eq!(s.take_command(), None);
            s.set_status(status(StorageState::Working {
                what: StorageJob::Backup,
                pct: 10,
            }));
            assert_eq!(t.ui.storage_command(backup), Err(StorageError::Busy));
            // No passphrase handed out yet: nothing to delete.
            assert_eq!(
                t.ui.storage_command(StorageCommand::DeleteBackup),
                Err(StorageError::Unavailable)
            );
            assert!(s.put_passphrase(&em_sdstore::passphrase(&mut TestRng(3))));
            assert_eq!(t.ui.storage_command(StorageCommand::DeleteBackup), Ok(()));
            assert_eq!(s.take_command(), Some(StorageCommand::DeleteBackup));
            // Once per backup.
            assert_eq!(
                t.ui.storage_command(StorageCommand::DeleteBackup),
                Err(StorageError::Unavailable)
            );
            // A failed backup (its file removed by the task) has nothing to delete either.
            assert!(s.put_passphrase(&em_sdstore::passphrase(&mut TestRng(4))));
            s.discard_passphrase();
            assert_eq!(
                t.ui.storage_command(StorageCommand::DeleteBackup),
                Err(StorageError::Unavailable)
            );
        }

        #[test]
        fn the_overflow_setting_goes_to_the_role_and_shows_in_the_status() {
            let mut t = T::new();
            let s = ready(&t);
            t.events();
            assert!(!t.ui.storage().overflow, "off by default");
            let r0 = t.ui.revisions().storage;
            assert_eq!(
                t.ui.storage_command(StorageCommand::SetOverflow(true)),
                Ok(())
            );
            assert!(t.ui.storage().overflow, "shown at once");
            assert!(t.ui.revisions().storage > r0);
            assert!(
                !t.role.overflow_on,
                "the role takes it at the next exchange"
            );
            assert_eq!(s.take_command(), None, "the storage task never sees it");
            t.x();
            assert!(t.role.overflow_on && t.ui.storage().overflow);
            assert_eq!(t.events(), [NodeEvent::Storage]);
            // The task's own status updates keep the setting.
            s.set_status(StorageStatus {
                free_mb: 5,
                ..status(StorageState::Ready)
            });
            assert!(t.ui.storage().overflow && s.status().overflow);
            assert_eq!(
                t.ui.storage_command(StorageCommand::SetOverflow(false)),
                Ok(())
            );
            t.x();
            assert!(!t.role.overflow_on && !t.ui.storage().overflow);
        }

        #[test]
        fn the_setting_is_accepted_without_a_card_and_while_a_job_runs() {
            let mut t = T::new();
            assert_eq!(
                t.ui.storage_command(StorageCommand::SetOverflow(true)),
                Ok(())
            );
            t.x();
            assert!(t.role.overflow_on);
            let s = ready(&t);
            s.set_status(status(StorageState::Working {
                what: StorageJob::Backup,
                pct: 10,
            }));
            assert_eq!(
                t.ui.storage_command(StorageCommand::SetOverflow(false)),
                Ok(())
            );
            t.x();
            assert!(!t.role.overflow_on);
        }

        #[test]
        fn a_setting_from_the_prefs_shows_in_the_status_at_boot() {
            let mut t = T::new();
            t.role.overflow_on = true;
            t.x();
            assert!(t.ui.storage().overflow);
        }

        #[test]
        fn the_passphrase_is_handed_over_once() {
            let mut t = T::new();
            let s = ready(&t);
            t.events();
            let p = em_sdstore::passphrase(&mut TestRng(7));
            let r0 = t.ui.revisions().storage;
            assert!(s.put_passphrase(&p));
            assert!(s.passphrase_waiting());
            assert!(t.ui.revisions().storage > r0);
            assert_eq!(t.events(), [NodeEvent::Storage]);
            let mut out = em_ui::model::Passphrase::new();
            assert!(t.ui.take_backup_passphrase(&mut out));
            assert_eq!(out.as_bytes(), p.as_bytes());
            assert_eq!(out.word(2), p.word(2).map(str::as_bytes));
            let mut again = em_ui::model::Passphrase::new();
            assert!(!t.ui.take_backup_passphrase(&mut again), "one-shot");
            assert!(again.is_empty());
            assert!(!s.passphrase_waiting());
            // A failed backup wipes one not taken.
            assert!(s.put_passphrase(&em_sdstore::passphrase(&mut TestRng(8))));
            s.discard_passphrase();
            assert!(!s.passphrase_waiting());
            assert!(!t.ui.take_backup_passphrase(&mut again));
            // A newer one replaces one not taken.
            let a = em_sdstore::passphrase(&mut TestRng(9));
            let b = em_sdstore::passphrase(&mut TestRng(10));
            assert!(s.put_passphrase(&a) && s.put_passphrase(&b));
            assert!(t.ui.take_backup_passphrase(&mut again));
            assert_eq!(again.as_bytes(), b.as_bytes());
        }

        #[test]
        fn the_contacts_restore_goes_to_the_role_and_snapshots_follow_the_tables() {
            let mut t = T::new();
            let s = ready(&t);
            let card = vec![7u8; 2 * embermesh::ui_tap::CONTACT_RECORD_SIZE];
            s.restore_contacts(zeroize::Zeroizing::new(card.clone()));
            t.x();
            assert_eq!(t.role.restored, [card]);
            assert!(s.take_snapshot().is_none(), "not before the delay");
            t.t += SNAPSHOT_DELAY_MS - 1;
            t.x();
            assert!(s.take_snapshot().is_none());
            t.t += 1;
            t.x();
            let snap = s.take_snapshot().expect("due");
            assert_eq!(snap.contacts[..], t.role.contacts[0].to_record());
            assert_eq!(snap.channels.len(), em_sdstore::CHANNEL_ENTRY_LEN);
            assert_eq!(snap.channels[0], 0, "channel index");
            assert_eq!(&snap.channels[5..11], b"Public");
            assert_eq!(snap.channels[37], 1, "the secret follows the name");
            assert!(!std::format!("{snap:?}").contains("Public"));
            let first = t.t;
            // No change, no snapshot.
            for _ in 0..3 {
                t.t += SNAPSHOT_DELAY_MS;
                t.x();
            }
            assert!(s.take_snapshot().is_none());
            // Changes: the next snapshot waits for 15 minutes since the last one, and covers
            // every change made meanwhile.
            t.role.table_gen += 1;
            t.x();
            t.t += SNAPSHOT_DELAY_MS;
            t.x();
            assert!(
                s.take_snapshot().is_none(),
                "the 60 s debounce alone is not enough"
            );
            t.role.table_gen += 1;
            t.x();
            t.t = first + SNAPSHOT_MIN_INTERVAL_MS - 1;
            t.x();
            assert!(s.take_snapshot().is_none());
            t.t = first + SNAPSHOT_MIN_INTERVAL_MS;
            t.x();
            assert!(s.take_snapshot().is_some());
            assert!(s.take_snapshot().is_none(), "one snapshot for both changes");
            // A change after a quiet spell longer than 15 minutes: 60 s is enough.
            t.t += 2 * SNAPSHOT_MIN_INTERVAL_MS;
            t.x();
            t.role.table_gen += 1;
            t.x();
            t.t += SNAPSHOT_DELAY_MS;
            t.x();
            assert!(s.take_snapshot().is_some());
        }

        #[test]
        fn a_requested_snapshot_comes_at_once_but_only_after_the_restore() {
            let mut t = T::new();
            let s = ready(&t);
            // Before the restore the request waits.
            s.request_snapshot();
            t.x();
            t.t += SNAPSHOT_MIN_INTERVAL_MS;
            t.x();
            assert!(s.take_snapshot().is_none());
            s.restore_contacts(zeroize::Zeroizing::new(Vec::new()));
            t.x();
            assert!(
                s.take_snapshot().is_some(),
                "served right after the restore"
            );
            // Unchanged tables, inside the 15 minutes: a request still produces one.
            t.t += 1000;
            t.x();
            assert!(s.take_snapshot().is_none());
            let at = t.t;
            s.request_snapshot();
            t.x();
            let snap = s.take_snapshot().expect("on request");
            assert_eq!(snap.contacts[..], t.role.contacts[0].to_record());
            // Served once.
            t.t += SNAPSHOT_DELAY_MS;
            t.x();
            assert!(s.take_snapshot().is_none());
            // A change after a request waits for 15 minutes since that snapshot.
            t.role.table_gen += 1;
            t.x();
            t.t = at + SNAPSHOT_MIN_INTERVAL_MS - 1;
            t.x();
            assert!(s.take_snapshot().is_none());
            t.t = at + SNAPSHOT_MIN_INTERVAL_MS;
            t.x();
            assert!(s.take_snapshot().is_some());
        }

        #[test]
        fn no_snapshot_replaces_contacts_that_were_not_taken_over() {
            let mut t = T::new();
            let s = ready(&t);
            let one = embermesh::ui_tap::CONTACT_RECORD_SIZE;
            let card = |n: usize| zeroize::Zeroizing::new(vec![0u8; n * one]);
            s.restore_contacts(card(3));
            s.request_snapshot();
            t.x();
            assert!(s.take_snapshot().is_some());

            // One made while the card was away lacks what only the next card has.
            s.request_snapshot();
            t.x();
            s.restore_contacts(card(4));
            assert!(s.take_snapshot().is_none());
            t.x();
            assert!(s.take_snapshot().is_some(), "made again with its contacts");

            // No memory for all contacts of the card, in the role or before.
            let long = |t: &mut T| {
                s.request_snapshot();
                for _ in 0..3 {
                    t.role.table_gen += 1;
                    t.t += SNAPSHOT_MIN_INTERVAL_MS;
                    t.x();
                    assert!(s.take_snapshot().is_none());
                }
            };
            t.role.overflow_room = 4;
            s.restore_contacts(card(5));
            long(&mut t);
            s.restore_contacts(card(4));
            t.x();
            assert!(s.take_snapshot().is_some(), "all of them again");
            s.contacts_not_restored();
            long(&mut t);
        }

        fn texts(s: &SdShared) -> Vec<String> {
            take_all(s)
                .iter()
                .map(|r| std::format!("{:?} {}", r.kind, String::from_utf8_lossy(r.text())))
                .collect()
        }

        /// The card's folder belongs to one identity.
        #[test]
        fn nothing_crosses_from_one_identity_to_the_next() {
            let mut t = T::new();
            let s = ready(&t);
            s.restore_contacts(zeroize::Zeroizing::new(Vec::new()));
            t.x();
            t.rx_dm(b"old");
            t.x();
            // Asked for with the old folder in mind.
            assert_eq!(t.ui.storage_command(StorageCommand::DeleteOtherIds), Ok(()));
            assert!(!s.identity_changed());

            // The change, and a message that may be from either side of it.
            t.role.identity = 1;
            t.rx_dm(b"with the change");
            t.x();
            assert!(s.identity_changed());
            assert_eq!(t.role.forgot, 1, "the contacts of the old folder");
            assert_eq!(s.take_command(), None);
            assert!(
                s.take_snapshot().is_some(),
                "the last one for the old folder"
            );
            t.rx_dm(b"new");
            t.x();
            // An old conversation is read, which is not for the new folder either.
            let conv = ConvId::Dm(BOB);
            t.ui.mark_read(conv);
            assert_eq!(s.records_waiting(), 1);
            assert_eq!(texts(&s), ["Msg old"]);
            // The session that ends hands over contacts it has just read.
            let merged = t.role.restored.len();
            s.restore_contacts(zeroize::Zeroizing::new(Vec::new()));
            s.request_snapshot();
            t.t += SNAPSHOT_MIN_INTERVAL_MS;
            t.x();
            assert_eq!(t.role.restored.len(), merged);
            assert!(s.take_snapshot().is_none());

            assert_eq!(
                s.start_identity(1, false),
                0,
                "all of the old ones were written"
            );
            assert!(!s.identity_changed());
            let new = texts(&s);
            assert_eq!(new[0], "Msg new");
            assert!(
                new[1..].iter().all(|r| r.starts_with("MarkRead")),
                "{new:?}"
            );
            // A snapshot only after the contacts of the new folder.
            t.x();
            assert!(s.take_snapshot().is_none());
            s.restore_contacts(zeroize::Zeroizing::new(Vec::new()));
            t.x();
            assert_eq!(t.role.restored.len(), merged + 1);
            assert!(s.take_snapshot().is_some());
            // The same session's identity again, as after a card that was away.
            t.rx_dm(b"more");
            t.x();
            assert_eq!(s.start_identity(1, false), 0);
            assert_eq!(texts(&s), ["Msg more"]);
        }

        /// "Delete folders of other identities" was meant for the ones of before the change: after it
        /// that would be the folder just left.
        #[test]
        fn no_command_waits_from_one_identity_to_the_next() {
            let mut t = T::new();
            let s = ready(&t);
            t.x();
            t.role.identity = 1;
            t.x();
            for c in [
                StorageCommand::DeleteOtherIds,
                StorageCommand::UseCard,
                StorageCommand::AcceptRollback,
                StorageCommand::Backup {
                    include_identity: true,
                },
                StorageCommand::ListFolder(FolderId(None)),
            ] {
                assert_eq!(t.ui.storage_command(c), Err(StorageError::Busy), "{c:?}");
            }
            // It is no command for the card.
            assert_eq!(
                t.ui.storage_command(StorageCommand::SetOverflow(true)),
                Ok(())
            );
            assert_eq!(s.take_command(), None);
            s.start_identity(1, false);
            assert_eq!(s.take_command(), None);
            assert_eq!(t.ui.storage_command(StorageCommand::DeleteOtherIds), Ok(()));
            // The change comes with the key, before an exchange has told of it.
            s.start_identity(2, false);
            assert_eq!(s.take_command(), None);
            // Without a card it is still that which is missing.
            t.role.identity = 3;
            t.x();
            s.set_status(status(StorageState::NoCard));
            assert_eq!(
                t.ui.storage_command(StorageCommand::DeleteOtherIds),
                Err(StorageError::Unavailable)
            );
        }

        #[test]
        fn a_new_identity_without_a_history_gets_nothing_of_the_one_before() {
            type Opened = fn(&SdShared);
            let opened: [Opened; 3] = [
                |s| s.restore_contacts(zeroize::Zeroizing::new(vec![7; 152])),
                |s| s.contacts_not_restored(),
                |s| s.contacts_held(),
            ];
            for (i, opened) in opened.into_iter().enumerate() {
                for change in [false, true] {
                    let mut t = T::without_a_history(HISTORY_CAP);
                    let s = ready(&t);
                    opened(&s);
                    if change {
                        t.role.identity = 1;
                        s.start_identity(1, false);
                        assert!(!s.identity_changed());
                    }
                    assert_eq!(s.contacts_whole(), !change && i == 2, "{i}");
                    // Now there is memory for the history.
                    t.x();
                    assert_eq!(t.role.restored.len(), usize::from(!change && i == 0));
                    assert_eq!(t.role.held, u32::from(!change && i == 1));
                    assert_eq!(s.contacts_whole(), !change && i != 1, "{i}");
                    // The new folder's own contacts go on from there.
                    s.restore_contacts(zeroize::Zeroizing::new(Vec::new()));
                    t.x();
                    assert_eq!(t.role.restored.last(), Some(&Vec::new()));
                    assert!(s.contacts_whole());
                }
            }
        }

        #[test]
        fn a_hold_of_the_overflow_is_not_for_the_next_identity() {
            let mut t = T::new();
            let s = ready(&t);
            s.contacts_not_restored();
            t.role.identity = 1;
            t.x();
            assert_eq!(t.role.held, 0);
        }

        #[test]
        fn a_key_that_is_changed_back_gets_its_records() {
            let mut t = T::new();
            let s = ready(&t);
            s.set_status(status(StorageState::Lost));
            t.rx_dm(b"a");
            t.x();
            t.role.identity = 1;
            t.x();
            t.rx_dm(b"between");
            t.x();
            t.role.identity = 2;
            t.x();
            t.rx_dm(b"c");
            t.x();
            assert_eq!(s.start_identity(2, true), 0);
            assert_eq!(texts(&s), ["Msg a", "Msg c"]);
            // And if it has changed again before the session.
            t.rx_dm(b"d");
            t.x();
            t.role.identity = 4;
            t.x();
            assert_eq!(s.start_identity(3, true), 0);
            assert!(s.identity_changed());
            assert_eq!(texts(&s), ["Msg d"]);
        }

        #[test]
        fn without_the_cards_contacts_the_overflow_is_off_until_the_next_opening() {
            let mut t = T::new();
            let s = ready(&t);
            s.contacts_not_restored();
            s.request_snapshot();
            t.x();
            assert_eq!(t.role.held, 1);
            assert!(!s.contacts_whole() && s.take_snapshot().is_none());
            t.x();
            assert_eq!(t.role.held, 1);
            // The next opening has memory, or the role has them all.
            s.restore_contacts(zeroize::Zeroizing::new(Vec::new()));
            t.x();
            assert!(s.contacts_whole() && s.take_snapshot().is_some());
            s.contacts_held();
            t.x();
            assert_eq!(t.role.held, 1);
            assert!(s.contacts_whole() && s.take_snapshot().is_some());
            // Not of another identity.
            t.role.identity = 1;
            t.x();
            s.contacts_held();
            s.contacts_not_restored();
            t.x();
            assert_eq!(t.role.held, 1);
            assert!(!s.contacts_whole());
        }

        #[test]
        fn what_the_old_folder_did_not_get_is_dropped() {
            let mut t = T::new();
            let s = ready(&t);
            s.set_status(status(StorageState::Lost));
            t.rx_dm(b"a");
            t.x();
            t.role.identity = 1;
            t.x();
            t.rx_dm(b"b");
            t.x();
            // Once more, before the card is back.
            t.role.identity = 2;
            t.x();
            t.rx_dm(b"c");
            t.x();
            assert_eq!(s.records_waiting(), 1, "for the first identity only");
            assert_eq!(s.start_identity(2, false), 1);
            assert_eq!(texts(&s), ["Msg c"]);

            // Another change between the key and the start of the session.
            t.role.identity = 3;
            t.x();
            t.role.identity = 4;
            t.x();
            t.rx_dm(b"d");
            t.x();
            s.start_identity(3, false);
            assert!(s.identity_changed());
            assert_eq!(s.records_waiting(), 0);
            assert!(texts(&s).is_empty());
            s.start_identity(4, false);
            assert!(!s.identity_changed());
            assert_eq!(texts(&s), ["Msg d"]);
        }

        #[test]
        fn a_full_outbox_drops_the_records_of_the_old_identity_first() {
            let mut t = T::new();
            let s = ready(&t);
            s.set_status(status(StorageState::Lost));
            for i in 0..4 {
                t.rx_dm(&[b'a' + i]);
                t.x();
            }
            t.role.identity = 1;
            t.x();
            for i in 0..OUTBOX_CAP - 2 {
                t.rx_dm(std::format!("{i}").as_bytes());
                t.x();
            }
            assert_eq!(s.records_waiting(), 2);
            assert_eq!(s.start_identity(1, false), 2);
            assert_eq!(s.records_waiting(), OUTBOX_CAP - 2);
            assert_eq!(texts(&s)[0], "Msg 0");
        }

        /// Journal records of an earlier boot, oldest first.
        fn old_boot() -> Vec<LogRecord> {
            let msg = |n: u32, conv: JConv, out: bool, text: &[u8]| {
                let mut r = LogRecord::new(RecordKind::Msg, conv, uid(OLD, n), 100 + n);
                r.outgoing = out;
                r.route = if out { 0xFF } else { 3 };
                r.snr_x4 = -6;
                r.delivery = if out {
                    JDelivery::Sending
                } else {
                    JDelivery::None
                };
                r.set_sender(if out { b"" } else { b"Bob" }).expect("fits");
                r.set_text(text).expect("fits");
                r
            };
            let mut acked = LogRecord::new(RecordKind::Delivery, JConv::Dm(BOB), uid(OLD, 2), 0);
            acked.delivery = JDelivery::Acked;
            vec![
                msg(1, JConv::Dm(BOB), false, b"old1"),
                msg(2, JConv::Dm(BOB), true, b"old2"),
                acked,
                LogRecord::new(RecordKind::MarkRead, JConv::Dm(BOB), uid(OLD, 2), 0),
                msg(3, JConv::Channel(0), false, b"chan"),
                msg(4, JConv::Dm(BOB), true, b"old4"),
            ]
        }

        /// The card does not say to which channel of a slot a message went.
        #[test]
        fn a_channel_message_of_an_earlier_boot_may_be_of_another_channel() {
            let mut t = T::new();
            let s = ready(&t);
            t.x();
            let mut recs = old_boot();
            for r in &mut recs {
                r.outgoing |= r.conv == JConv::Channel(0);
            }
            recs.reverse();
            assert_eq!(s.preload_older(&recs), 4);
            for (conv, other) in [(ConvId::Channel(0), true), (ConvId::Dm(BOB), false)] {
                let mut n = 0;
                t.ui.messages(conv, None, 10, &mut |m| {
                    assert_eq!(m.other_channel, other, "{conv:?}");
                    n += 1;
                });
                assert!(n > 0);
            }
        }

        #[test]
        fn older_messages_are_preloaded_below_the_live_ones() {
            let mut t = T::new();
            let s = ready(&t);
            t.rx_dm(b"live");
            t.x();
            take_all(&s);
            let mut recs = old_boot();
            recs.reverse(); // as read_newest hands them over
            let r0 = t.ui.revisions();
            assert_eq!(s.preload_older(&recs), 4);
            assert!(t.ui.revisions().messages > r0.messages);
            let mut got = Vec::new();
            t.ui.messages(ConvId::Dm(BOB), None, 10, &mut |m| got.push(m.clone()));
            let texts: Vec<&str> = got.iter().map(|m| m.text.as_str()).collect();
            assert_eq!(texts, ["old1", "old2", "old4", "live"]);
            assert!(got.windows(2).all(|w| w[0].id < w[1].id));
            assert!(got[..3].iter().all(|m| m.id.0 < LIVE_BASE));
            assert_eq!(got[3].id.0, LIVE_BASE);
            assert_eq!(got[0].sender.as_str(), "Bob");
            assert_eq!(got[0].route, Route::Flood { hops: 3 });
            assert_eq!(got[1].delivery, Some(Delivery::Acked));
            assert_eq!(got[2].delivery, Some(Delivery::Failed), "never finished");
            // Paging back from the live message reaches the preloaded ones.
            let mut page = Vec::new();
            t.ui.messages(ConvId::Dm(BOB), Some(got[3].id), 2, &mut |m| {
                page.push(m.text.clone())
            });
            assert_eq!(page, ["old2", "old4"]);
            // Unread: the live one, and the channel message after no mark-read.
            let c = convs(&t);
            assert!(c.contains(&(ConvId::Dm(BOB), 1)), "{c:?}");
            assert!(c.contains(&(ConvId::Channel(0), 1)), "{c:?}");
            // No journal records for what was preloaded, and only one preload.
            assert_eq!(s.records_waiting(), 0);
            assert_eq!(s.preload_older(&recs), 0);
            // A retry of an old failed message journals under its old uid.
            t.ui.retry(got[2].id).expect("retry");
            let r = take_all(&s);
            assert_eq!(r.len(), 1);
            assert_eq!((r[0].kind, r[0].uid), (RecordKind::Delivery, uid(OLD, 4)));
            // Reading the channel journals the old uid of its newest message.
            t.ui.mark_read(ConvId::Channel(0));
            let r = take_all(&s);
            assert_eq!((r[0].kind, r[0].uid), (RecordKind::MarkRead, uid(OLD, 3)));
        }

        #[test]
        fn a_preload_takes_the_newest_that_fit() {
            let mut t = T::with_cap(4);
            let s = ready(&t);
            t.rx_dm(b"live");
            t.x();
            let mut recs = old_boot();
            recs.reverse();
            assert_eq!(s.preload_older(&recs), 3);
            let mut texts = Vec::new();
            for conv in [ConvId::Dm(BOB), ConvId::Channel(0)] {
                t.ui.messages(conv, None, 10, &mut |m| texts.push(m.text.clone()));
            }
            assert_eq!(texts, ["old2", "old4", "live", "chan"]);
            // The live messages go on evicting the oldest as before.
            t.rx_dm(b"live2");
            t.x();
            let mut n = 0;
            t.ui.messages(ConvId::Dm(BOB), None, 10, &mut |_| n += 1);
            assert_eq!(n, 3);
            // A full history of live messages takes nothing.
            let mut full = T::with_cap(2);
            full.rx_dm(b"a");
            full.rx_dm(b"b");
            full.x();
            assert_eq!(full.bridge.preload_older(&recs), 0);
        }
    }

    // ---- generic settings --------------------------------------------------------------------

    fn read(v: UiPrefVal) -> UiPrefRead {
        UiPrefRead {
            value: v,
            applied: None,
            supported: true,
        }
    }

    /// A bridge whose role offers a few generic settings, read once.
    fn with_prefs() -> T {
        let mut t = T::new();
        t.role.settings_on = true;
        let p = &mut t.role.prefs;
        p.insert(
            UiPref::Name,
            read(UiPrefVal::Text(
                heapless::Vec::from_slice(b"Node").expect("fits"),
            )),
        );
        p.insert(UiPref::Brightness, read(UiPrefVal::Int(50)));
        p.insert(UiPref::ScreenTimeout, read(UiPrefVal::Int(20)));
        p.insert(UiPref::WakeOnMessage, read(UiPrefVal::Bool(false)));
        p.insert(
            UiPref::TxPower,
            UiPrefRead {
                applied: Some(UiPrefVal::Int(12)),
                ..read(UiPrefVal::Int(10))
            },
        );
        p.insert(UiPref::Bluetooth, read(UiPrefVal::Bool(true)));
        p.insert(UiPref::RxDutyCycle, read(UiPrefVal::Bool(false)));
        p.insert(UiPref::BlePin, read(UiPrefVal::Pin(0)));
        p.insert(
            UiPref::FemRxGain,
            UiPrefRead {
                supported: false,
                ..read(UiPrefVal::Bool(true))
            },
        );
        p.insert(
            UiPref::FindAllow,
            read(UiPrefVal::Keys(heapless::Vec::new())),
        );
        p.insert(UiPref::Restart, read(UiPrefVal::Action));
        p.insert(
            UiPref::DefaultFloodScope,
            read(UiPrefVal::Text(heapless::Vec::new())),
        );
        t.t += STATUS_PERIOD_MS;
        t.x();
        t
    }

    #[test]
    fn generic_settings_are_read_with_this_nodes_descriptor() {
        let mut t = T::new();
        assert_eq!(t.ui.setting(SettingId::Name), None, "nothing offered");
        assert_eq!(
            t.ui.setting_set(SettingId::Name, &settings::text("x")),
            Err(SetError::Unavailable)
        );
        assert_eq!(t.ui.display_prefs(), DisplayPrefs::default());
        assert_eq!(t.bridge.backlight_pct(), 100, "full until read");
        let rev0 = t.ui.settings_rev();
        t = with_prefs();
        assert_ne!(t.ui.settings_rev(), rev0);
        let name = t.ui.setting(SettingId::Name).expect("offered");
        assert_eq!(name.value, settings::text("Node"));
        assert_eq!(name.pending, None);
        assert_eq!(
            t.ui.setting(SettingId::Radio),
            None,
            "not offered by this role"
        );
        // The TX power range is the board's; the power in force is what runs.
        let tx = t.ui.setting(SettingId::TxPower).expect("tx");
        let SettingKind::Int(spec) = tx.desc.kind else {
            panic!("int");
        };
        assert_eq!((spec.min, spec.max), (-9, 22));
        assert_eq!(tx.value, SettingValue::Int(12));
        assert_eq!(tx.pending, Some(SettingValue::Int(10)));
        assert!(t.ui.restart_pending());
        let fem = t.ui.setting(SettingId::FemRxGain).expect("fem");
        assert!(!fem.desc.supported && !fem.desc.reason.is_empty());
        assert_eq!(
            t.ui.setting_set(SettingId::FemRxGain, &SettingValue::Bool(false)),
            Err(SetError::Unavailable)
        );
        assert!(
            t.ui.setting(SettingId::DefaultFloodScope)
                .expect("scope")
                .desc
                .read_only
        );
        // Display prefs and the backlight.
        let d = t.ui.display_prefs();
        assert_eq!(
            (d.screen_off_s, d.brightness_pct, d.wake_on_message),
            (20, 50, false)
        );
        assert_eq!(t.bridge.backlight_pct(), 50);
        t.ui.preview_brightness(Some(80));
        assert_eq!(t.bridge.backlight_pct(), 80, "the preview wins");
        t.ui.preview_brightness(Some(3));
        assert_eq!(t.bridge.backlight_pct(), 10, "never below the floor");
        t.ui.preview_brightness(None);
        assert_eq!(t.bridge.backlight_pct(), 50, "back to the saved value");
        // Nothing moves without a change.
        let rev = t.ui.settings_rev();
        t.t += STATUS_PERIOD_MS;
        t.x();
        assert_eq!(t.ui.settings_rev(), rev);
        // A value changed elsewhere (the phone app, the CLI) shows at the next refresh.
        t.role
            .prefs
            .insert(UiPref::Brightness, read(UiPrefVal::Int(90)));
        t.t += STATUS_PERIOD_MS;
        t.x();
        assert_ne!(t.ui.settings_rev(), rev);
        assert_eq!(t.bridge.backlight_pct(), 90);
        // The PIN never shows in debug output.
        let pin = t.ui.setting(SettingId::BlePin).expect("pin");
        let shown = std::format!("{pin:?}");
        assert!(shown.contains("redacted"), "{shown}");
    }

    #[test]
    fn a_refusal_never_carries_control_bytes_to_the_screen() {
        let raw: heapless::String<64> =
            heapless::String::try_from("Error:\r\nline\x1b[2J").expect("fits");
        assert_eq!(
            settings::outcome(&UiPrefReply::Refused(raw)),
            Err(SetError::Refused(Reason::from_str_lossy(
                "Error:  line [2J"
            )))
        );
    }

    #[test]
    fn a_generic_change_is_checked_queued_run_once_and_reported() {
        let mut t = with_prefs();
        // Checked at once against the descriptor: nothing queued.
        assert!(matches!(
            t.ui.setting_set(SettingId::Brightness, &SettingValue::Int(5)),
            Err(SetError::Invalid(_))
        ));
        assert!(matches!(
            t.ui.setting_check(SettingId::ScreenTimeout, &SettingValue::Int(301)),
            Err(SetError::Invalid(_))
        ));
        assert_eq!(
            t.ui.setting_check(SettingId::ScreenTimeout, &SettingValue::Int(300)),
            Ok(())
        );
        assert_eq!(
            t.ui.setting_set(SettingId::Brightness, &SettingValue::Int(70)),
            Ok(())
        );
        assert_eq!(
            t.ui.setting_set(SettingId::ScreenTimeout, &SettingValue::Int(30)),
            Err(SetError::Busy),
            "one at a time"
        );
        assert_eq!(
            t.ui.settings_command(&SettingsCommand::Restart),
            Err(SettingsError::Busy),
            "shared with the older commands"
        );
        assert!(t.role.prefs_ran.is_empty(), "nothing runs on the UI's side");
        assert_eq!(t.ui.take_setting_result(), None, "not yet");
        t.x();
        assert_eq!(t.role.prefs_ran, ["Brightness Int(70)"]);
        assert_eq!(
            t.ui.take_setting_result(),
            Some(SettingResult {
                id: SettingId::Brightness,
                result: Ok(SetOutcome::Applied)
            })
        );
        assert_eq!(t.ui.take_setting_result(), None, "once");
        // Read again at once.
        assert_eq!(
            t.ui.setting(SettingId::Brightness).map(|s| s.value),
            Some(SettingValue::Int(70))
        );
        assert_eq!(t.bridge.backlight_pct(), 70);
        t.x();
        assert_eq!(t.role.prefs_ran.len(), 1, "not run again");
        // A legacy command now goes through, and a generic one waits behind it.
        assert_eq!(t.ui.settings_command(&SettingsCommand::Restart), Ok(()));
        assert_eq!(
            t.ui.setting_set(SettingId::Brightness, &SettingValue::Int(40)),
            Err(SetError::Busy)
        );
        t.x();
        let _ = t.events();
        // Each reply maps to the UI's result; a refusal keeps the node's words.
        for (reply, want) in [
            (UiPrefReply::RestartNeeded, Ok(SetOutcome::RestartPending)),
            (UiPrefReply::Restarting, Ok(SetOutcome::Restarting)),
            (UiPrefReply::PoweringOff, Ok(SetOutcome::PoweringOff)),
            (
                UiPrefReply::refused("Error: af must be 0-9"),
                Err(SetError::Refused(Reason::from_str_lossy(
                    "Error: af must be 0-9",
                ))),
            ),
            (UiPrefReply::Unsupported, Err(SetError::Unavailable)),
        ] {
            t.role.pref_reply = reply;
            assert_eq!(
                t.ui.setting_set(SettingId::Restart, &SettingValue::Action),
                Ok(())
            );
            t.x();
            assert_eq!(
                t.ui.take_setting_result(),
                Some(SettingResult {
                    id: SettingId::Restart,
                    result: want
                })
            );
        }
    }

    #[test]
    fn restart_settings_show_the_boot_value_and_the_pending_one() {
        let mut t = with_prefs();
        let rx = t.ui.setting(SettingId::RxDutyCycle).expect("rx duty");
        assert_eq!((rx.value, rx.pending), (SettingValue::Bool(false), None));
        t.role.pref_reply = UiPrefReply::RestartNeeded;
        assert_eq!(
            t.ui.setting_set(SettingId::RxDutyCycle, &SettingValue::Bool(true)),
            Ok(())
        );
        t.x();
        assert_eq!(
            t.ui.take_setting_result().map(|r| r.result),
            Some(Ok(SetOutcome::RestartPending))
        );
        let rx = t.ui.setting(SettingId::RxDutyCycle).expect("rx duty");
        assert_eq!(
            rx.value,
            SettingValue::Bool(false),
            "still off until the restart"
        );
        assert_eq!(rx.pending, Some(SettingValue::Bool(true)));
        assert!(t.ui.restart_pending());
        // Set back: nothing pending for it any more (the TX power still is).
        assert_eq!(
            t.ui.setting_set(SettingId::RxDutyCycle, &SettingValue::Bool(false)),
            Ok(())
        );
        t.x();
        assert_eq!(
            t.ui.setting(SettingId::RxDutyCycle)
                .expect("rx duty")
                .pending,
            None
        );
        t.role.prefs.get_mut(&UiPref::TxPower).expect("tx").applied = None;
        t.t += STATUS_PERIOD_MS;
        t.x();
        assert!(!t.ui.restart_pending());
    }

    #[test]
    fn bluetooth_takes_effect_at_once_and_never_waits_for_a_restart() {
        let mut t = with_prefs();
        t.role.pref_reply = UiPrefReply::Saved;
        assert_eq!(
            t.ui.setting_set(SettingId::Bluetooth, &SettingValue::Bool(false)),
            Ok(())
        );
        t.x();
        assert_eq!(
            t.ui.take_setting_result().map(|r| r.result),
            Some(Ok(SetOutcome::Applied))
        );
        let bt = t.ui.setting(SettingId::Bluetooth).expect("bt");
        assert!(!bt.desc.restart);
        assert_eq!((bt.value, bt.pending), (SettingValue::Bool(false), None));
    }

    #[test]
    fn lists_change_one_entry_at_a_time_and_stop_when_full() {
        let mut t = with_prefs();
        assert_eq!(
            t.ui.setting_set(SettingId::FindAllow, &SettingValue::List(KeyList::new())),
            Err(SetError::Unavailable),
            "a list is not set whole"
        );
        assert_eq!(t.ui.setting_list_add(SettingId::FindAllow, [7; 8]), Ok(()));
        t.x();
        assert_eq!(
            t.role.prefs_ran,
            ["FindAllow [7, 7, 7, 7, 7, 7, 7, 7] true"]
        );
        assert_eq!(
            t.ui.take_setting_result().map(|r| r.result),
            Some(Ok(SetOutcome::Applied))
        );
        assert_eq!(
            t.ui.setting_list_remove(SettingId::FindAllow, [7; 8]),
            Ok(())
        );
        t.x();
        assert!(t.role.prefs_ran[1].ends_with("false"));
        let _ = t.ui.take_setting_result();
        // Not a list.
        assert_eq!(
            t.ui.setting_list_add(SettingId::Name, [1; 8]),
            Err(SetError::Unavailable)
        );
        // Full: refused at once.
        let full: heapless::Vec<[u8; 8], 8> = (0..8u8).map(|i| [i; 8]).collect();
        t.role
            .prefs
            .insert(UiPref::FindAllow, read(UiPrefVal::Keys(full)));
        t.t += STATUS_PERIOD_MS;
        t.x();
        assert!(matches!(
            t.ui.setting_list_add(SettingId::FindAllow, [9; 8]),
            Err(SetError::Invalid(_))
        ));
        assert_eq!(
            t.ui.setting_list_remove(SettingId::FindAllow, [1; 8]),
            Ok(())
        );
    }

    #[test]
    fn every_setting_maps_to_its_own_role_setting_and_back() {
        let mut seen = std::collections::HashSet::new();
        for (i, &id) in SettingId::ALL.iter().enumerate() {
            assert_eq!(id as usize, i, "slots are indexed by the id");
            match settings::pref_of(id) {
                Some(pref) => assert!(seen.insert(pref), "{id:?}"),
                None => assert_eq!(id, SettingId::AppVolume),
            }
        }
        for v in [
            SettingValue::Action,
            SettingValue::Bool(true),
            SettingValue::Int(-720),
            SettingValue::Bits(0x12),
            settings::text("Trail Deck"),
            SettingValue::Pin(123_456),
            SettingValue::Radio(RadioParams {
                freq_khz: 906_000,
                bw_hz: 250_000,
                sf: 11,
                cr: 5,
            }),
            SettingValue::List((0..3u8).map(|i| [i; 8]).collect()),
        ] {
            assert_eq!(settings::to_ui(&settings::to_role(&v)), v);
        }
    }

    static SYSTEM_READS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

    /// A platform read that numbers its readings (in `static_ram`).
    fn read_system() -> SystemInfo {
        let n = SYSTEM_READS.fetch_add(1, core::sync::atomic::Ordering::SeqCst) + 1;
        SystemInfo {
            static_ram: Some(n),
            ..SystemInfo::default()
        }
    }

    #[test]
    fn system_info_is_read_every_five_seconds_not_every_second() {
        let mut t = T::new();
        // A platform with no System info: the node offers none.
        assert_eq!(t.ui.system_info(), None);
        let facts = PlatformFacts {
            system: Some(SystemRead(read_system)),
            ..FACTS
        };
        let first = SYSTEM_READS.load(core::sync::atomic::Ordering::SeqCst);
        let step = |t: &mut T| {
            t.t += STATUS_PERIOD_MS;
            t.rig.clock.set(t.t);
            let mut sys = t.rig.sys();
            t.bridge.exchange(&mut t.role, &mut sys, &facts);
        };
        step(&mut t);
        let one = t.ui.system_info().expect("read at the first exchange");
        assert_eq!(one.static_ram, Some(first + 1));
        // The status moves each second; the reading does not.
        for _ in 0..(SYSTEM_PERIOD_MS / STATUS_PERIOD_MS - 1) {
            step(&mut t);
            assert_eq!(t.ui.system_info().as_ref(), Some(&one));
        }
        assert_eq!(
            SYSTEM_READS.load(core::sync::atomic::Ordering::SeqCst),
            first + 1
        );
        // A period after the first reading there is a new one, and then it waits again.
        step(&mut t);
        assert_eq!(
            t.ui.system_info().and_then(|i| i.static_ram),
            Some(first + 2)
        );
        step(&mut t);
        assert_eq!(
            SYSTEM_READS.load(core::sync::atomic::Ordering::SeqCst),
            first + 2
        );
    }

    #[test]
    fn a_platform_without_system_info_offers_none() {
        let mut t = T::new();
        for _ in 0..6 {
            t.t += STATUS_PERIOD_MS;
            t.rig.clock.set(t.t);
            let mut sys = t.rig.sys();
            t.bridge.exchange(&mut t.role, &mut sys, &FACTS);
        }
        assert_eq!(t.ui.system_info(), None);
    }

    // ---- message detail: path, repeats, resend, trace -----------------------------------------

    /// A known contact whose key starts with `prefix`.
    fn add_contact(t: &mut T, prefix: &[u8], name: &[u8], adv: u8) {
        let mut key = [0u8; 32];
        key[..prefix.len()].copy_from_slice(prefix);
        key[31] = t.role.contacts.len() as u8; // keys differ past the prefix
        let mut c = ContactInfo::new(Identity::new(key));
        c.name[..name.len()].copy_from_slice(name);
        c.adv_type = adv;
        c.lastmod = RTC - 10;
        c.out_path_len = meshcore::chat::OUT_PATH_UNKNOWN;
        t.role.contacts.push(c);
        t.role.table_gen += 1;
    }

    const REPEATER: u8 = meshcore::advert::ADV_TYPE_REPEATER;
    const CHAT: u8 = meshcore::advert::ADV_TYPE_CHAT;

    /// Bob sends a flood message that came through `path` (`size`-byte hashes), heard at `rssi`.
    fn rx_flood(t: &mut T, path: &[u8], size: u8, rssi: i16, text: &[u8]) -> MsgId {
        let count = (path.len() / usize::from(size)) as u8;
        t.role.tap.push_msg(
            TapFrom::Contact(BOB),
            TXT_TYPE_PLAIN,
            RTC - 5,
            ((size - 1) << 6) | count,
            8,
            text,
        );
        t.role.tap.note_rx(path, rssi);
        t.x();
        let ev = t.events();
        match ev.last() {
            Some(NodeEvent::NewMessage { id, .. }) => *id,
            other => panic!("no message: {other:?}"),
        }
    }

    fn name_of(h: &Hop) -> Option<&str> {
        h.name.as_deref()
    }

    #[test]
    fn a_received_path_is_decoded_and_its_hops_are_named() {
        let mut t = T::new();
        add_contact(&mut t, &[0xA1], b"Ridge", REPEATER);
        // Two repeaters share B2: neither is named.
        add_contact(&mut t, &[0xB2, 0x01], b"Hill", REPEATER);
        add_contact(&mut t, &[0xB2, 0x02], b"Dale", REPEATER);
        // D4 is a companion: a hop may still resolve to it, being the only match.
        add_contact(&mut t, &[0xD4], b"Dana", CHAT);
        // E5 matches a repeater and a companion: the repeater is the hop.
        add_contact(&mut t, &[0xE5, 0x01], b"Peak", REPEATER);
        add_contact(&mut t, &[0xE5, 0x02], b"Eve", CHAT);
        let id = rx_flood(&mut t, &[0xA1, 0xB2, 0xC3, 0xD4, 0xE5], 1, -91, b"hi");
        t.x();
        let d = t.ui.message_detail(id).expect("a detail");
        assert_eq!((d.hop_count, d.rssi_dbm), (5, Some(-91)));
        let hops: Vec<_> = d
            .hops
            .iter()
            .map(|h| (h.hash[0], name_of(h), h.ambiguous))
            .collect();
        assert_eq!(
            hops,
            [
                (0xA1, Some("Ridge"), false),
                (0xB2, None, true),
                (0xC3, None, false),
                (0xD4, Some("Dana"), false),
                (0xE5, Some("Peak"), false),
            ]
        );
        assert!(d.hops.iter().all(|h| h.size == 1 && h.snr_x4.is_none()));
        assert_eq!(d.trace, TraceView::Idle);
        assert!(d.repeats.is_empty() && !d.repeats_tracked);
    }

    #[test]
    fn a_longer_hash_tells_apart_what_a_short_one_cannot() {
        let mut t = T::new();
        add_contact(&mut t, &[0xB2, 0x01], b"Hill", REPEATER);
        add_contact(&mut t, &[0xB2, 0x02], b"Dale", REPEATER);
        // Two-byte hashes: B2 01 is Hill alone, B2 03 is nobody, B2 alone would be ambiguous.
        let id = rx_flood(&mut t, &[0xB2, 0x01, 0xB2, 0x03], 2, -80, b"hi");
        let d = t.ui.message_detail(id).expect("a detail");
        let hops: Vec<_> = d
            .hops
            .iter()
            .map(|h| (h.hash[..2].to_vec(), name_of(h), h.ambiguous, h.size))
            .collect();
        assert_eq!(
            hops,
            [
                (vec![0xB2, 0x01], Some("Hill"), false, 2),
                (vec![0xB2, 0x03], None, false, 2)
            ]
        );
        // A three-byte hash is read the same way.
        let id = rx_flood(&mut t, &[0xB2, 0x02, 0x00], 3, -80, b"again");
        let d = t.ui.message_detail(id).expect("a detail");
        assert_eq!((d.hops.len(), d.hops[0].size), (1, 3));
        assert_eq!(name_of(&d.hops[0]), Some("Dale"), "B2 02 00 is Dale alone");
        let id = rx_flood(&mut t, &[0xB2, 0x02, 0x07], 3, -80, b"once more");
        let d = t.ui.message_detail(id).expect("a detail");
        assert_eq!(name_of(&d.hops[0]), None, "the third byte differs");
    }

    #[test]
    fn a_path_longer_than_the_kept_bytes_keeps_the_count() {
        let mut t = T::new();
        let path: Vec<u8> = (1..=20).collect();
        let id = rx_flood(&mut t, &path, 1, -100, b"far");
        let d = t.ui.message_detail(id).expect("a detail");
        assert_eq!(d.hop_count, 20);
        assert_eq!(d.hops.len(), 16, "the first sixteen are kept");
        assert_eq!(d.hops[15].hash[0], 16);
    }

    #[test]
    fn a_direct_message_has_no_hops_and_unknown_ids_have_no_detail() {
        let mut t = T::new();
        t.rx_dm(b"close by");
        t.role.tap.note_rx(&[], -60);
        t.x();
        let ev = t.events();
        let Some(NodeEvent::NewMessage { id, .. }) = ev.last() else {
            panic!("{ev:?}");
        };
        let d = t.ui.message_detail(*id).expect("a detail");
        assert_eq!((d.hop_count, d.hops.len(), d.rssi_dbm), (0, 0, Some(-60)));
        assert_eq!(t.ui.message_detail(MsgId(9999)), None);
    }

    /// A channel message sent from the screen whose packet hash is `hash`.
    fn channel_sent(t: &mut T, hash: [u8; 8]) -> MsgId {
        let id =
            t.ui.send_text(ConvId::Channel(0), "to all")
                .expect("queued");
        t.role
            .replies
            .push_back(UiReply::ChannelSent { ts: RTC + 1, hash });
        t.x();
        id
    }

    fn heard(hash: [u8; 8], hop: u8) -> TapHeard {
        TapHeard {
            hash,
            hop: [hop, 0, 0],
            size: 1,
            snr_x4: 0,
        }
    }

    #[test]
    fn repeats_heard_are_counted_per_repeater_and_named() {
        let mut t = T::new();
        add_contact(&mut t, &[0xA1], b"Ridge", REPEATER);
        let id = channel_sent(&mut t, [7; 8]);
        t.events();
        let d = t.ui.message_detail(id).expect("a detail");
        assert!(d.repeats_tracked && d.repeats.is_empty());
        for h in [0xA1, 0xA1, 0xC3, 0xA1] {
            t.role.tap.push_heard(heard([7; 8], h));
        }
        // Another packet's repeat counts for nobody.
        t.role.tap.push_heard(heard([8; 8], 0x55));
        t.x();
        let d = t.ui.message_detail(id).expect("a detail");
        let who: Vec<_> = d.repeats.iter().map(|h| (h.hash[0], name_of(h))).collect();
        assert_eq!(who, [(0xA1, Some("Ridge")), (0xC3, None)]);
        assert!(!d.repeats_more);
        // One event per new repeater, none for a repeat of one already counted.
        assert_eq!(
            t.events(),
            [NodeEvent::Detail { id }, NodeEvent::Detail { id }]
        );
    }

    #[test]
    fn at_most_twelve_repeaters_are_counted() {
        let mut t = T::new();
        let id = channel_sent(&mut t, [7; 8]);
        for h in 0..20u8 {
            t.role.tap.push_heard(heard([7; 8], h));
            t.x();
        }
        let d = t.ui.message_detail(id).expect("a detail");
        assert_eq!((d.repeats.len(), d.repeats_more), (12, true));
    }

    #[test]
    fn only_the_last_eight_flooded_sends_keep_counting() {
        let mut t = T::new();
        let ids: Vec<MsgId> = (1..=9u8).map(|i| channel_sent(&mut t, [i; 8])).collect();
        let tracked = |t: &T, id| t.ui.message_detail(id).is_some_and(|d| d.repeats_tracked);
        assert!(!tracked(&t, ids[0]), "the oldest was evicted");
        assert!(ids[1..].iter().all(|&i| tracked(&t, i)));
        t.role.tap.push_heard(heard([1; 8], 5));
        t.x();
        assert_eq!(
            t.ui.message_detail(ids[0]).map(|d| d.repeats.len()),
            Some(0)
        );
    }

    #[test]
    fn a_message_that_was_not_flooded_counts_no_repeats() {
        let mut t = T::new();
        let id = t.ui.send_text(ConvId::Dm(BOB), "direct").expect("queued");
        // Sent along a path: no hash.
        t.role.replies.push_back(UiReply::DmSent {
            ts: RTC + 1,
            ack: 5,
            flood: false,
            timeout_ms: 5000,
            hash: [0; 8],
        });
        t.x();
        let d = t.ui.message_detail(id).expect("a detail");
        assert!(
            !d.repeats_tracked && d.can_resend,
            "a DM can be retried, not counted"
        );
        t.role.tap.push_heard(heard([5; 8], 1));
        t.x();
        assert_eq!(t.ui.message_detail(id).map(|d| d.repeats.len()), Some(0));
    }

    #[test]
    fn a_flooded_retry_is_a_new_packet_and_counts_from_zero() {
        let mut t = T::new();
        let id = t.ui.send_text(ConvId::Dm(BOB), "flooded").expect("queued");
        let flooded = |ack, hash| UiReply::DmSent {
            ts: RTC + 1,
            ack,
            flood: true,
            timeout_ms: 5000,
            hash,
        };
        t.role.replies.push_back(flooded(5, [5; 8]));
        t.x();
        t.role.tap.push_heard(heard([5; 8], 1));
        t.x();
        assert_eq!(t.ui.message_detail(id).map(|d| d.repeats.len()), Some(1));
        t.t += 6000;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
        t.ui.retry(id).expect("queued");
        t.role.replies.push_back(flooded(6, [6; 8]));
        t.x();
        assert_eq!(t.ui.message_detail(id).map(|d| d.repeats.len()), Some(0));
        t.role.tap.push_heard(heard([5; 8], 2));
        t.role.tap.push_heard(heard([6; 8], 3));
        t.x();
        let d = t.ui.message_detail(id).expect("a detail");
        assert_eq!(d.repeats.len(), 1);
        assert_eq!(d.repeats[0].hash[0], 3, "only the new packet's repeater");
    }

    #[test]
    fn an_app_send_is_counted_too() {
        let mut t = T::new();
        t.role.tap.push_sent(&TapSent {
            to: TapFrom::Channel(0),
            origin: TapOrigin::App,
            ts: RTC + 2,
            attempt: 0,
            ack: 0,
            timeout_ms: 0,
            flood: false,
            hash: [3; 8],
            text: b"from the phone",
        });
        t.x();
        let id = match t.events().last() {
            Some(NodeEvent::NewMessage { id, .. }) => *id,
            other => panic!("{other:?}"),
        };
        t.role.tap.push_heard(heard([3; 8], 0x66));
        t.x();
        let d = t.ui.message_detail(id).expect("a detail");
        assert_eq!(d.repeats.len(), 1);
        assert!(t.ui.message(id).expect("stored").via_app);
        assert_eq!(t.ui.resend(id), Ok(()), "a phone send can be resent too");
        t.x();
        assert_eq!(t.role.ran.last().map(|r| r.0), Some("resend"));
        assert_eq!(t.role.ran.last().map(|r| r.3.clone()), Some(vec![3; 8]));
    }

    #[test]
    fn a_channel_resend_sends_the_same_packet_by_hash() {
        let mut t = T::new();
        let id = channel_sent(&mut t, [7; 8]);
        t.role.replies.push_back(UiReply::Resent);
        assert_eq!(t.ui.resend(id), Ok(()));
        t.x();
        assert_eq!(t.role.ran.last(), Some(&("resend", 0, None, vec![7; 8])));
        // The message is unchanged by it: same delivery, same time, same text.
        let m = t.ui.message(id).expect("stored");
        assert_eq!((m.delivery, m.time), (Some(Delivery::Sent), RTC + 1));
        // Still resendable and still counting.
        t.role.tap.push_heard(heard([7; 8], 1));
        t.x();
        assert_eq!(t.ui.message_detail(id).map(|d| d.repeats.len()), Some(1));
    }

    #[test]
    fn resend_checks_what_it_is_asked_to_resend() {
        let mut t = T::new();
        assert_eq!(t.ui.resend(MsgId(9999)), Err(SendError::NotFound));
        t.rx_dm(b"theirs");
        t.x();
        let ev = t.events();
        let Some(NodeEvent::NewMessage { id: theirs, .. }) = ev.last() else {
            panic!("{ev:?}");
        };
        assert_eq!(t.ui.resend(*theirs), Err(SendError::NotFound), "not ours");
        // A channel message with no remembered packet.
        let id =
            t.ui.send_text(ConvId::Channel(0), "no hash")
                .expect("queued");
        t.role.replies.push_back(UiReply::ChannelSent {
            ts: RTC + 1,
            hash: [0; 8],
        });
        t.x();
        assert_eq!(t.ui.resend(id), Err(SendError::Expired));
        // Transmit off.
        let id = channel_sent(&mut t, [9; 8]);
        t.ui.0.with(|s| {
            if let Some(st) = s.status.as_mut() {
                st.radio.state = RadioState::TxOff;
            }
        });
        assert_eq!(t.ui.resend(id), Err(SendError::TxOff));
        assert!(t.role.ran.iter().all(|r| r.0 != "resend"));
    }

    #[test]
    fn a_direct_message_resend_is_the_standard_retry_with_the_same_timestamp() {
        let mut t = T::new();
        let id = t.ui.send_text(ConvId::Dm(BOB), "retry me").expect("queued");
        t.role.replies.push_back(sent(42, RTC + 1, 5000));
        t.x();
        t.role.tap.push_ack(42, 800);
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
        // Retry refuses a delivered message; Resend (after the user confirmed) does not.
        assert_eq!(t.ui.retry(id), Err(SendError::NotFound));
        assert_eq!(t.ui.resend(id), Ok(()));
        assert_eq!(t.delivery(id), Some(Delivery::Sending), "back in flight");
        // While it waits to go out it cannot be resent again.
        assert_eq!(t.ui.resend(id), Err(SendError::NotFound));
        t.role.replies.push_back(sent(43, RTC + 1, 5000));
        t.x();
        // Same timestamp, the next attempt, the same text.
        assert_eq!(
            t.role.ran.last(),
            Some(&("dm", 1, Some(RTC + 1), b"retry me".to_vec()))
        );
        assert_eq!(t.ui.message(id).expect("stored").time, RTC + 1);
        // Still one message: a retry is no new entry.
        let mut n = 0;
        t.ui.messages(ConvId::Dm(BOB), None, 100, &mut |_| n += 1);
        assert_eq!(n, 1);
        // Its new ACK settles it.
        t.role.tap.push_ack(43, 500);
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Acked));
    }

    #[test]
    fn the_retry_of_a_failed_message_still_works_as_before() {
        let mut t = T::new();
        let id = t.ui.send_text(ConvId::Dm(BOB), "fails").expect("queued");
        t.role.replies.push_back(sent(42, RTC + 1, 5000));
        t.x();
        t.t += 6000;
        t.x();
        assert_eq!(t.delivery(id), Some(Delivery::Failed));
        assert_eq!(t.ui.retry(id), Ok(()));
        t.role.replies.push_back(sent(43, RTC + 1, 5000));
        t.x();
        assert_eq!(
            t.role.ran.last(),
            Some(&("dm", 1, Some(RTC + 1), b"fails".to_vec()))
        );
    }

    /// Bob with a path of two repeaters.
    fn bob_with_path(t: &mut T) {
        t.role.contacts[0].out_path_len = 2;
        t.role.table_gen += 1;
        t.x();
    }

    fn trace_answer(tag: u32) -> TapTrace {
        let mut hashes = [0u8; embermesh::ui_tap::TAP_TRACE_HOPS * 3];
        hashes[..3].copy_from_slice(&[0xA1, 0xB2, 0xA1]);
        let mut snrs = [0i8; embermesh::ui_tap::TAP_TRACE_HOPS];
        snrs[..3].copy_from_slice(&[8, -16, 20]);
        TapTrace {
            tag,
            size: 1,
            hops: 3,
            hashes,
            snrs,
            end_snr_x4: 28,
        }
    }

    #[test]
    fn a_trace_is_sent_waits_and_shows_each_hop_with_its_snr() {
        let mut t = T::new();
        add_contact(&mut t, &[0xA1], b"Ridge", REPEATER);
        bob_with_path(&mut t);
        let id = rx_flood(&mut t, &[0xA1], 1, -90, b"trace me");
        t.events();
        assert_eq!(t.ui.trace(id), Ok(()));
        assert_eq!(
            t.ui.message_detail(id).map(|d| d.trace),
            Some(TraceView::Waiting),
            "asked for: waiting from the start"
        );
        assert_eq!(t.ui.trace(id), Err(SendError::Busy), "one at a time");
        t.role.replies.push_back(UiReply::TraceSent {
            tag: 77,
            timeout_ms: 3000,
        });
        t.x();
        assert_eq!(t.role.ran.last(), Some(&("trace", 0, None, BOB.to_vec())));
        assert_eq!(t.events(), [NodeEvent::Detail { id }]);
        // An answer to another trace is ignored.
        t.role.tap.push_trace(trace_answer(78));
        t.x();
        assert_eq!(
            t.ui.message_detail(id).map(|d| d.trace),
            Some(TraceView::Waiting)
        );
        t.role.tap.push_trace(trace_answer(77));
        t.x();
        assert_eq!(t.events(), [NodeEvent::Detail { id }]);
        let Some(TraceView::Done { hops, end_snr_x4 }) = t.ui.message_detail(id).map(|d| d.trace)
        else {
            panic!("not done");
        };
        assert_eq!(end_snr_x4, 28);
        let v: Vec<_> = hops
            .iter()
            .map(|h| (h.hash[0], name_of(h), h.snr_x4))
            .collect();
        assert_eq!(
            v,
            [
                (0xA1, Some("Ridge"), Some(8)),
                (0xB2, None, Some(-16)),
                (0xA1, Some("Ridge"), Some(20)),
                (0, Some("me"), Some(28)),
            ]
        );
        // Done: another trace may be asked for.
        assert_eq!(t.ui.trace(id), Ok(()));
    }

    #[test]
    fn a_trace_nobody_answers_times_out() {
        let mut t = T::new();
        bob_with_path(&mut t);
        let id = rx_flood(&mut t, &[0xA1], 1, -90, b"x");
        t.events();
        t.ui.trace(id).expect("queued");
        t.role.replies.push_back(UiReply::TraceSent {
            tag: 5,
            timeout_ms: 3000,
        });
        t.x();
        t.events();
        t.t += 3000;
        t.x();
        assert_eq!(
            t.ui.message_detail(id).map(|d| d.trace),
            Some(TraceView::Waiting)
        );
        t.t += TRACE_SLACK_MS;
        t.x();
        assert_eq!(
            t.ui.message_detail(id).map(|d| d.trace),
            Some(TraceView::TimedOut)
        );
        assert_eq!(t.events(), [NodeEvent::Detail { id }]);
        // A late answer changes nothing.
        t.role.tap.push_trace(trace_answer(5));
        t.x();
        assert_eq!(
            t.ui.message_detail(id).map(|d| d.trace),
            Some(TraceView::TimedOut)
        );
    }

    #[test]
    fn a_trace_the_role_refuses_is_shown_as_failed() {
        let mut t = T::new();
        bob_with_path(&mut t);
        let id = rx_flood(&mut t, &[0xA1], 1, -90, b"x");
        t.events();
        t.ui.trace(id).expect("queued");
        t.role
            .replies
            .push_back(UiReply::Refused(UiRefusal::NoPacket));
        t.x();
        assert_eq!(
            t.ui.message_detail(id).map(|d| d.trace),
            Some(TraceView::Failed)
        );
        assert_eq!(t.events(), [NodeEvent::Detail { id }]);
    }

    #[test]
    fn a_trace_needs_a_received_dm_a_known_path_and_transmit_on() {
        let mut t = T::new();
        // No path to Bob.
        let id = rx_flood(&mut t, &[0xA1], 1, -90, b"x");
        assert_eq!(t.ui.trace(id), Err(SendError::NoPath));
        // Direct (zero hops): nothing to trace.
        t.role.contacts[0].out_path_len = 0;
        t.role.table_gen += 1;
        t.x();
        assert_eq!(t.ui.trace(id), Err(SendError::NoPath));
        bob_with_path(&mut t);
        // Not for our own messages, channel messages or unknown ids.
        let mine = channel_sent(&mut t, [7; 8]);
        assert_eq!(t.ui.trace(mine), Err(SendError::NotFound));
        assert_eq!(t.ui.trace(MsgId(9999)), Err(SendError::NotFound));
        t.role.tap.push_msg(
            TapFrom::Channel(0),
            TXT_TYPE_PLAIN,
            RTC - 3,
            1,
            4,
            b"Ann: hello",
        );
        t.x();
        let ev = t.events();
        let Some(NodeEvent::NewMessage { id: chan, .. }) = ev.last() else {
            panic!("{ev:?}");
        };
        assert_eq!(t.ui.trace(*chan), Err(SendError::NotFound));
        // Transmit off.
        t.ui.0.with(|s| {
            if let Some(st) = s.status.as_mut() {
                st.radio.state = RadioState::TxOff;
            }
        });
        assert_eq!(t.ui.trace(id), Err(SendError::TxOff));
        assert!(t.role.ran.iter().all(|r| r.0 != "trace"), "nothing was run");
    }

    #[test]
    fn evicting_a_message_forgets_its_repeats_and_trace() {
        let mut t = T::with_cap(4);
        bob_with_path(&mut t);
        let rx = rx_flood(&mut t, &[0xA1], 1, -90, b"x");
        t.ui.trace(rx).expect("queued");
        t.role.replies.push_back(UiReply::TraceSent {
            tag: 5,
            timeout_ms: 3000,
        });
        t.x();
        let sent = channel_sent(&mut t, [7; 8]);
        for i in 0..4 {
            t.rx_dm(&[b'a' + i]);
            t.x();
        }
        assert!(t.ui.message_detail(rx).is_none() && t.ui.message_detail(sent).is_none());
        t.role.tap.push_heard(heard([7; 8], 1));
        t.role.tap.push_trace(trace_answer(5));
        t.x();
        // Nothing to show, nothing to crash on; a new trace can be asked for.
        assert_eq!(t.ui.trace(MsgId(1)), Err(SendError::NotFound));
    }
}
