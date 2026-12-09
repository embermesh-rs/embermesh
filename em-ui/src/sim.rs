//! Host simulator: a fake node with realistic data, scripted screens, and PNG rendering.
//! No window system: every screen is rendered to a buffer and written as a PNG.

use std::collections::VecDeque;
use std::string::String;
use std::vec::Vec;

use crate::app::Ui;
use crate::canvas::Canvas;
use crate::dirty::{DirtyList, StripPlan};
use crate::geom::{HEIGHT, Rect, WIDTH};
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::*;

/// Wall clock of the sample data: 2026-12-08 12:41:07 UTC.
pub const SAMPLE_NOW: u32 = 1_796_733_667;

fn name(s: &str) -> Name {
    let mut n = Name::new();
    for c in s.chars() {
        if n.push(c).is_err() {
            break;
        }
    }
    n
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

const fn prefix(seed: u8) -> [u8; 6] {
    [
        seed,
        seed ^ 0x5A,
        seed.wrapping_mul(3),
        0x11,
        0x22,
        seed.wrapping_add(7),
    ]
}

/// Prefix of the sample contact "Amélie" (the busiest DM).
pub const SAMPLE_PREFIX_AMELIE: [u8; 6] = prefix(2);

/// A scripted node for the simulator and the tests.
pub struct FakeNode {
    /// Node status, edit freely and call [`FakeNode::touch_status`].
    pub status: NodeStatus,
    /// Conversations, newest first.
    pub convs: Vec<ConvSummary>,
    /// Contacts, last heard first.
    pub contacts: Vec<ContactSummary>,
    /// Channels by index.
    pub channels: Vec<ChannelSummary>,
    /// Every message, oldest first.
    pub msgs: Vec<Message>,
    /// Revision counters.
    pub revs: Revisions,
    /// Pending events.
    pub events: VecDeque<NodeEvent>,
    /// Result [`UiNode::send_text`] returns instead of queueing, when set.
    pub send_error: Option<SendError>,
    /// Texts passed to `send_text` (for tests).
    pub sent: Vec<String>,
    /// Adverts requested.
    pub adverts: Vec<AdvertKind>,
    /// Card state; edit through [`FakeNode::set_storage`] so the revision moves.
    pub storage: StorageStatus,
    /// Storage commands received, oldest first.
    pub storage_cmds: Vec<StorageCommand>,
    /// Refuses every storage command with this error, when set.
    pub storage_error: Option<StorageError>,
    /// The passphrase of the backup in progress, until the UI takes it.
    pub pending_passphrase: Option<Passphrase>,
    /// The packet log, newest first; edit through [`FakeNode::log_packet`].
    pub packets: Vec<PacketInfo>,
    /// What the screen may edit (`None`: read-only pages).
    pub limits: Option<SettingsLimits>,
    /// Settings commands received, oldest first.
    pub settings_cmds: Vec<SettingsCommand>,
    /// Refuses every settings command at once with this error, when set.
    pub settings_error: Option<SettingsError>,
    next_id: u32,
}

/// The TX power range of the sample node (an SX1262 board).
pub const SAMPLE_LIMITS: SettingsLimits = SettingsLimits {
    tx_min_dbm: -9,
    tx_max_dbm: 22,
};

/// The words of the fake backup passphrase (eight letters in several, to test the widths).
pub const SAMPLE_PASSPHRASE: &str =
    "mushroom-shuffle-umbrella-whisper-tomorrow-zebra-orphan-cabbage";

impl FakeNode {
    fn base_status() -> NodeStatus {
        let mut key = [0u8; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(0xA1);
        }
        NodeStatus {
            name: name("ZDeck01"),
            pub_key: key,
            firmware: "1.19.0.1",
            build: "tdeck-ui 2026-12-08",
            uptime_s: 5_400,
            clock: Some(SAMPLE_NOW),
            battery: Some(Battery {
                mv: 4012,
                percent: 87,
                charging: Some(false),
            }),
            gps: None,
            radio: RadioInfo {
                state: RadioState::Ok,
                freq_khz: 910_525,
                bw_hz: 62_500,
                sf: 7,
                cr: 5,
                tx_dbm: 22,
                preset: Some(name("USA/Canada")),
            },
            last_heard: Some(Heard {
                name: name("Hopper-rpt"),
                age_s: 125,
                snr_x4: Some(-32),
            }),
            ble: BleInfo {
                enabled: true,
                connected: true,
                bonded: Some(true),
                pin: Some(123_456),
            },
            contacts_known: 0,
            unread_total: 0,
        }
    }

    /// A node with nothing in it: empty lists and no messages.
    pub fn empty() -> Self {
        let mut n = FakeNode {
            status: Self::base_status(),
            convs: Vec::new(),
            contacts: Vec::new(),
            channels: Vec::new(),
            msgs: Vec::new(),
            revs: Revisions::default(),
            events: VecDeque::new(),
            send_error: None,
            sent: Vec::new(),
            adverts: Vec::new(),
            storage: StorageStatus::default(),
            storage_cmds: Vec::new(),
            storage_error: None,
            pending_passphrase: None,
            packets: Vec::new(),
            limits: Some(SAMPLE_LIMITS),
            settings_cmds: Vec::new(),
            settings_error: None,
            next_id: 1,
        };
        n.status.last_heard = None;
        n.status.ble.connected = false;
        n.status.ble.bonded = Some(false);
        n.status.battery = None;
        n.status.clock = None;
        n.refresh_counts();
        n
    }

    /// A node with a few DMs, channels, long and Latin-1 names, unread counts, failed and
    /// acknowledged messages.
    pub fn sample() -> Self {
        let mut n = Self::empty();
        n.status.clock = Some(SAMPLE_NOW);
        n.status.battery = Some(Battery {
            mv: 4012,
            percent: 87,
            charging: Some(false),
        });
        n.status.last_heard = Some(Heard {
            name: name("Hopper-rpt"),
            age_s: 125,
            snr_x4: Some(-32),
        });
        n.status.ble.connected = true;
        n.status.ble.bonded = Some(true);

        let contacts: [(&str, ContactKind, Option<u32>, PathInfo, bool); 10] = [
            (
                "Hopper-rpt",
                ContactKind::Repeater,
                Some(125),
                PathInfo::Direct,
                false,
            ),
            (
                "Am\u{e9}lie",
                ContactKind::Companion,
                Some(600),
                PathInfo::Hops(2),
                true,
            ),
            (
                "Bj\u{f6}rn",
                ContactKind::Companion,
                Some(3_700),
                PathInfo::Unknown,
                true,
            ),
            (
                "Gr\u{fc}\u{df}e-Room",
                ContactKind::Room,
                Some(9_000),
                PathInfo::Hops(1),
                true,
            ),
            (
                "Zo\u{eb}'s Tracker",
                ContactKind::Sensor,
                Some(90_000),
                PathInfo::Hops(3),
                false,
            ),
            (
                "Northridge Mountain-Top Relay 07",
                ContactKind::Repeater,
                Some(200_000),
                PathInfo::Hops(4),
                false,
            ),
            (
                "Ren\u{e9}e",
                ContactKind::Companion,
                Some(300_000),
                PathInfo::Direct,
                true,
            ),
            (
                "Ola \u{d8}stby",
                ContactKind::Companion,
                Some(400_000),
                PathInfo::Hops(2),
                true,
            ),
            (
                "Kowalski",
                ContactKind::Companion,
                None,
                PathInfo::Unknown,
                true,
            ),
            (
                "Fern Hill Lookout",
                ContactKind::Repeater,
                Some(1_000_000),
                PathInfo::Hops(2),
                false,
            ),
        ];
        for (i, (nm, kind, age, path, can_chat)) in contacts.into_iter().enumerate() {
            let p = prefix(i as u8 + 1);
            let mut k8 = [0u8; 8];
            k8[..6].copy_from_slice(&p);
            k8[6] = 0xC0;
            k8[7] = i as u8;
            n.contacts.push(ContactSummary {
                prefix: p,
                key_prefix8: k8,
                name: name(nm),
                kind,
                last_heard_age_s: age,
                path,
                can_chat,
            });
        }
        n.status.contacts_known = 36;

        n.channels = alloc_channels();
        let amelie = ConvId::Dm(prefix(2));
        let hopper = ConvId::Dm(prefix(1));
        let public = ConvId::Channel(0);
        let trail = ConvId::Channel(1);
        let ops = ConvId::Channel(2);
        let longname = ConvId::Dm(prefix(6));

        let t0 = SAMPLE_NOW - 3 * 3600;
        n.push_in(
            hopper,
            "Hopper-rpt",
            "Are you at the trailhead?",
            t0,
            Route::Direct,
            Some(-32),
        );
        n.push_out(hopper, "on my way", t0 + 120, Delivery::Failed, true);
        n.push_in(amelie, "Am\u{e9}lie", "Caf\u{e9} at ten? The usual place by the old bridge works for me, but I can also do the one near the market if the bridge is closed again.", t0 + 600, Route::Flood { hops: 2 }, Some(18));
        n.push_out(
            amelie,
            "Sounds good, see you there",
            t0 + 700,
            Delivery::Acked,
            false,
        );
        n.push_in(
            amelie,
            "Am\u{e9}lie",
            "Great. Bring the map.",
            t0 + 760,
            Route::Flood { hops: 2 },
            Some(14),
        );
        n.push_out(amelie, "Will do", t0 + 800, Delivery::Sent, false);
        n.push_in(
            amelie,
            "Am\u{e9}lie",
            "Running 5 min late, sorry!",
            SAMPLE_NOW - 7 * 60,
            Route::Flood { hops: 2 },
            Some(10),
        );
        n.push_in(
            amelie,
            "Am\u{e9}lie",
            "Also: my battery is almost dead.",
            SAMPLE_NOW - 6 * 60,
            Route::Flood { hops: 2 },
            Some(10),
        );
        for i in 0..6u32 {
            n.push_in(
                public,
                if i % 2 == 0 { "Kowalski" } else { "Ren\u{e9}e" },
                "Anyone on air near the ridge? Signal check please.",
                SAMPLE_NOW - 9000 + i * 600,
                Route::Flood { hops: 3 },
                Some(-12),
            );
        }
        n.push_out(
            public,
            "Reading you loud and clear",
            SAMPLE_NOW - 3000,
            Delivery::Sent,
            false,
        );
        n.push_in(
            trail,
            "Ola \u{d8}stby",
            "Trail is clear past the second gate",
            SAMPLE_NOW - 86_400 * 2,
            Route::Flood { hops: 1 },
            Some(22),
        );
        n.push_in(
            ops,
            "Operator",
            "Net starts at 19:00 local",
            SAMPLE_NOW - 86_400 * 12,
            Route::Unknown,
            None,
        );
        n.push_in(
            longname,
            "Northridge Mountain-Top Relay 07",
            "Telemetry nominal",
            SAMPLE_NOW - 86_400 * 4,
            Route::Flood { hops: 4 },
            Some(-20),
        );

        n.rebuild_convs(&[amelie, public, hopper, trail, longname, ops]);
        for (ago, kind, from, hops, snr, rssi) in [
            (
                4_000u32,
                0x04u8,
                "Fern Hill Lookout",
                2u8,
                Some(-40i8),
                Some(-118i16),
            ),
            (3_000, 0x05, "", 3, Some(-12), Some(-104)),
            (1_500, 0x03, "", 0, Some(30), Some(-71)),
            (900, 0x08, "Bj\u{f6}rn", 1, Some(6), Some(-95)),
            (600, 0x04, "Am\u{e9}lie", 2, Some(18), Some(-88)),
            (420, 0x02, "Am\u{e9}lie", 2, Some(10), Some(-90)),
            (360, 0x02, "Am\u{e9}lie", 2, Some(10), Some(-91)),
            (200, 0x09, "", 1, None, Some(-99)),
            (125, 0x04, "Hopper-rpt", 0, Some(-32), Some(-108)),
            (40, 0x0E, "", 0, Some(-60), Some(-121)),
        ] {
            n.log_packet(PacketInfo {
                time: Some(SAMPLE_NOW - ago),
                kind: PacketKind::from_payload_type(kind),
                from: name(from),
                hops,
                snr_x4: snr,
                rssi_dbm: rssi,
            });
        }
        for c in &mut n.convs {
            c.unread = match c.id {
                x if x == amelie => 2,
                x if x == public => 1,
                x if x == trail => 0,
                _ => 0,
            };
        }
        n.refresh_counts();
        n
    }

    /// A node whose radio is still starting.
    pub fn starting() -> Self {
        let mut n = Self::sample();
        n.status.radio.state = RadioState::Starting;
        n.status.last_heard = None;
        n
    }

    /// A node whose radio failed.
    pub fn radio_fault() -> Self {
        let mut n = Self::sample();
        n.status.radio.state = RadioState::Fault;
        n
    }

    fn push(&mut self, mut m: Message) -> MsgId {
        let id = MsgId(self.next_id);
        self.next_id += 1;
        m.id = id;
        self.msgs.push(m);
        self.revs.messages += 1;
        id
    }

    /// Adds an incoming message (no event, no unread bump).
    pub fn push_in(
        &mut self,
        conv: ConvId,
        sender: &str,
        body: &str,
        time: u32,
        route: Route,
        snr_x4: Option<i8>,
    ) -> MsgId {
        self.push(Message {
            id: MsgId(0),
            conv,
            outgoing: false,
            sender: name(sender),
            time,
            text: text(body),
            delivery: None,
            route,
            snr_x4,
            sent_as_flood: false,
        })
    }

    /// Adds an own message.
    pub fn push_out(
        &mut self,
        conv: ConvId,
        body: &str,
        time: u32,
        delivery: Delivery,
        flood: bool,
    ) -> MsgId {
        self.push(Message {
            id: MsgId(0),
            conv,
            outgoing: true,
            sender: Name::new(),
            time,
            text: text(body),
            delivery: Some(delivery),
            route: Route::Unknown,
            snr_x4: None,
            sent_as_flood: flood,
        })
    }

    /// A message arrives from the network: stored, unread bumped, event queued.
    pub fn arrive(&mut self, conv: ConvId, sender: &str, body: &str, time: u32) -> MsgId {
        let id = self.push_in(conv, sender, body, time, Route::Flood { hops: 1 }, Some(8));
        self.rebuild_convs_keep_unread(conv, true);
        self.events.push_back(NodeEvent::NewMessage { conv, id });
        id
    }

    /// Changes the delivery state of an own message and queues the event.
    pub fn deliver(&mut self, id: MsgId, state: Delivery) {
        if let Some(m) = self.msgs.iter_mut().find(|m| m.id == id) {
            m.delivery = Some(state);
        }
        self.revs.messages += 1;
        self.events.push_back(NodeEvent::Delivery { id, state });
    }

    /// Rebuilds the conversation list after messages were pushed directly (tests).
    pub fn refresh_for_test(&mut self) {
        let order: Vec<ConvId> = self.convs.iter().map(|c| c.id).collect();
        let unread: Vec<u16> = self.convs.iter().map(|c| c.unread).collect();
        self.rebuild_convs(&order);
        for (c, u) in self.convs.iter_mut().zip(unread) {
            c.unread = u;
        }
        self.refresh_counts();
    }

    /// A sample node with a card in use: 15 GB, a fifth full, two backups.
    pub fn with_card() -> Self {
        let mut n = Self::sample();
        n.set_storage(|s| {
            *s = StorageStatus {
                state: StorageState::Ready,
                total_mb: 15_193,
                free_mb: 12_410,
                messages: 18_342,
                last_backup: Some(SAMPLE_NOW - 3 * 86_400 - 5_000),
                backups: 2,
                warn: false,
                other_ids: 0,
                overflow: false,
                damaged: false,
                rebuilt: false,
            };
        });
        n
    }

    /// Edits the card state, moves the storage revision and queues the event.
    pub fn set_storage(&mut self, f: impl FnOnce(&mut StorageStatus)) {
        f(&mut self.storage);
        self.revs.storage += 1;
        self.events.push_back(NodeEvent::Storage);
    }

    /// Logs a received packet (it becomes the newest) and moves the packet revision.
    pub fn log_packet(&mut self, p: PacketInfo) {
        self.packets.insert(0, p);
        self.revs.packets += 1;
    }

    /// Bumps the status revision after editing [`FakeNode::status`].
    pub fn touch_status(&mut self) {
        self.revs.status += 1;
    }

    fn conv_kind(&self, conv: ConvId) -> (Name, ConvKind) {
        match conv {
            ConvId::Dm(p) => match self.contacts.iter().find(|c| c.prefix == p) {
                Some(c) => (c.name.clone(), ConvKind::Dm(c.kind)),
                None => (name("Unknown"), ConvKind::Dm(ContactKind::Unknown)),
            },
            ConvId::Channel(i) => match self.channels.iter().find(|c| c.idx == i) {
                Some(c) => (c.name.clone(), ConvKind::Channel(c.kind)),
                None => (name("Channel"), ConvKind::Channel(ChannelKind::Private)),
            },
        }
    }

    fn summary_of(&self, conv: ConvId, unread: u16) -> Option<ConvSummary> {
        let last = self.msgs.iter().rev().find(|m| m.conv == conv)?;
        let (nm, kind) = self.conv_kind(conv);
        Some(ConvSummary {
            id: conv,
            kind,
            name: nm,
            last_time: last.time,
            preview: text(&last.text),
            preview_sender: last.sender.clone(),
            preview_from_me: last.outgoing,
            unread,
        })
    }

    fn rebuild_convs(&mut self, order: &[ConvId]) {
        self.convs = order
            .iter()
            .filter_map(|c| self.summary_of(*c, 0))
            .collect();
        self.revs.convs += 1;
    }

    fn rebuild_convs_keep_unread(&mut self, conv: ConvId, bump: bool) {
        let old_unread = self
            .convs
            .iter()
            .find(|c| c.id == conv)
            .map_or(0, |c| c.unread);
        let unread = old_unread + u16::from(bump);
        let Some(s) = self.summary_of(conv, unread) else {
            return;
        };
        self.convs.retain(|c| c.id != conv);
        self.convs.insert(0, s);
        if let ConvId::Channel(i) = conv
            && let Some(c) = self.channels.iter_mut().find(|c| c.idx == i)
        {
            c.unread = unread;
            self.revs.channels += 1;
        }
        self.revs.convs += 1;
        self.refresh_counts();
    }

    fn refresh_counts(&mut self) {
        self.status.unread_total = self.convs.iter().map(|c| c.unread).sum();
        self.revs.status += 1;
        self.revs.contacts += 1;
        self.revs.channels += 1;
        self.revs.convs += 1;
    }
}

fn alloc_channels() -> Vec<ChannelSummary> {
    let mut v = Vec::new();
    for (idx, nm, kind, unread, last) in [
        (
            0u8,
            "Public",
            ChannelKind::Public,
            1u16,
            Some(SAMPLE_NOW - 3000),
        ),
        (
            1,
            "#trailcrew",
            ChannelKind::Hashtag,
            0,
            Some(SAMPLE_NOW - 86_400 * 2),
        ),
        (
            2,
            "Ops Net",
            ChannelKind::Private,
            0,
            Some(SAMPLE_NOW - 86_400 * 12),
        ),
        (3, "#emergency", ChannelKind::Hashtag, 0, None),
    ] {
        v.push(ChannelSummary {
            idx,
            name: name(nm),
            kind,
            unread,
            last_time: last,
        });
    }
    v
}

impl UiNode for FakeNode {
    fn revisions(&self) -> Revisions {
        self.revs
    }

    fn status(&self) -> NodeStatus {
        self.status.clone()
    }

    fn for_each_conversation(&self, f: &mut dyn FnMut(&ConvSummary)) {
        self.convs.iter().for_each(f);
    }

    fn for_each_contact(&self, f: &mut dyn FnMut(&ContactSummary)) {
        self.contacts.iter().for_each(f);
    }

    fn for_each_channel(&self, f: &mut dyn FnMut(&ChannelSummary)) {
        self.channels.iter().for_each(f);
    }

    fn messages(
        &self,
        conv: ConvId,
        before: Option<MsgId>,
        max: usize,
        f: &mut dyn FnMut(&Message),
    ) -> usize {
        let all: Vec<&Message> = self.msgs.iter().filter(|m| m.conv == conv).collect();
        let end = match before {
            Some(b) => all.iter().position(|m| m.id == b).unwrap_or(all.len()),
            None => all.len(),
        };
        let start = end.saturating_sub(max);
        all[start..end].iter().for_each(|m| f(m));
        end - start
    }

    fn message(&self, id: MsgId) -> Option<Message> {
        self.msgs.iter().find(|m| m.id == id).cloned()
    }

    fn max_text_bytes(&self, conv: ConvId) -> usize {
        match conv {
            ConvId::Dm(_) => TEXT_MAX,
            ConvId::Channel(_) => TEXT_MAX - (self.status.name.len() + 2),
        }
    }

    fn take_event(&mut self) -> Option<NodeEvent> {
        self.events.pop_front()
    }

    fn send_text(&mut self, conv: ConvId, body: &str) -> Result<MsgId, SendError> {
        if let Some(e) = self.send_error {
            return Err(e);
        }
        if body.is_empty() {
            return Err(SendError::Empty);
        }
        if body.len() > self.max_text_bytes(conv) {
            return Err(SendError::TooLong);
        }
        self.sent.push(String::from(body));
        let id = self.push_out(conv, body, SAMPLE_NOW, Delivery::Sending, false);
        self.rebuild_convs_keep_unread(conv, false);
        Ok(id)
    }

    fn retry(&mut self, id: MsgId) -> Result<(), SendError> {
        let m = self
            .msgs
            .iter_mut()
            .find(|m| m.id == id)
            .ok_or(SendError::NotFound)?;
        m.delivery = Some(Delivery::Sending);
        self.revs.messages += 1;
        Ok(())
    }

    fn mark_read(&mut self, conv: ConvId) {
        for c in &mut self.convs {
            if c.id == conv {
                c.unread = 0;
            }
        }
        if let ConvId::Channel(i) = conv {
            for c in &mut self.channels {
                if c.idx == i {
                    c.unread = 0;
                }
            }
        }
        self.refresh_counts();
    }

    fn send_advert(&mut self, kind: AdvertKind) {
        self.adverts.push(kind);
        self.events.push_back(NodeEvent::AdvertDone(Ok(())));
    }

    fn storage(&self) -> StorageStatus {
        self.storage
    }

    fn storage_command(&mut self, cmd: StorageCommand) -> Result<(), StorageError> {
        if let Some(e) = self.storage_error {
            return Err(e);
        }
        self.storage_cmds.push(cmd);
        match cmd {
            StorageCommand::UseCard | StorageCommand::AcceptRollback => {
                self.set_storage(|s| s.state = StorageState::Ready);
            }
            StorageCommand::Backup { .. } => {
                let mut p = Passphrase::new();
                p.set(SAMPLE_PASSPHRASE.as_bytes());
                self.pending_passphrase = Some(p);
                self.set_storage(|s| {
                    s.state = StorageState::Working {
                        what: StorageJob::Backup,
                        pct: 0,
                    }
                });
            }
            StorageCommand::DeleteBackup => {
                self.set_storage(|s| s.state = StorageState::Ready);
            }
            StorageCommand::DeleteOtherIds => self.set_storage(|s| s.other_ids = 0),
            StorageCommand::SetOverflow(on) => self.set_storage(|s| s.overflow = on),
        }
        Ok(())
    }

    fn take_backup_passphrase(&mut self, out: &mut Passphrase) -> bool {
        match self.pending_passphrase.take() {
            // The taken copy drops (and wipes) here.
            Some(p) => out.set(p.as_bytes()),
            None => false,
        }
    }

    fn for_each_packet(&self, max: usize, f: &mut dyn FnMut(&PacketInfo)) {
        self.packets.iter().take(max).for_each(f);
    }

    fn settings_limits(&self) -> Option<SettingsLimits> {
        self.limits
    }

    /// Acts like the node's CLI: `set name` refuses the characters `[ ] \ : , ? *`, `set radio`
    /// and `set tx` save for the next boot (a radio change closes the transmit gate until then),
    /// `reboot` restarts. The result arrives as an event.
    fn settings_command(&mut self, cmd: &SettingsCommand) -> Result<(), SettingsError> {
        if self.limits.is_none() {
            return Err(SettingsError::Unavailable);
        }
        if let Some(e) = self.settings_error {
            return Err(e);
        }
        self.settings_cmds.push(cmd.clone());
        let r = match cmd {
            SettingsCommand::SetName(n) => {
                if n.bytes().any(|b| b"[]\\:,?*".contains(&b)) {
                    Err(SettingsError::Refused)
                } else {
                    self.status.name = n.clone();
                    Ok(SettingsOutcome::Saved)
                }
            }
            SettingsCommand::SetRadio(r) => {
                self.status.radio.freq_khz = r.freq_khz;
                self.status.radio.bw_hz = r.bw_hz;
                self.status.radio.sf = r.sf;
                self.status.radio.cr = r.cr;
                self.status.radio.state = RadioState::TxOff;
                Ok(SettingsOutcome::RestartNeeded)
            }
            SettingsCommand::SetTxPower(d) => {
                if !(SAMPLE_LIMITS.tx_min_dbm..=SAMPLE_LIMITS.tx_max_dbm).contains(d) {
                    Err(SettingsError::Refused)
                } else {
                    self.status.radio.tx_dbm = *d;
                    Ok(SettingsOutcome::RestartNeeded)
                }
            }
            SettingsCommand::Restart => Ok(SettingsOutcome::Restarting),
        };
        self.revs.status += 1;
        self.events.push_back(NodeEvent::Settings(r));
        Ok(())
    }
}

// ---- rendering -----------------------------------------------------------------------------

/// Renders the whole screen with one canvas. RGB565 big-endian, 320 x 240.
pub fn render_full(ui: &Ui) -> Vec<u8> {
    let mut buf = std::vec![0u8; WIDTH as usize * HEIGHT as usize * 2];
    let mut c = Canvas::new(Rect::SCREEN, &mut buf);
    ui.draw(&mut c);
    buf
}

/// Renders the whole screen strip by strip (as the firmware does) and stitches the strips.
pub fn render_via_strips(ui: &Ui, max_pixels: usize) -> Vec<u8> {
    let mut out = std::vec![0u8; WIDTH as usize * HEIGHT as usize * 2];
    for strip in StripPlan::new(&DirtyList::full(), max_pixels) {
        let mut buf = std::vec![0u8; strip.area() as usize * 2];
        let mut c = Canvas::new(strip, &mut buf);
        ui.draw(&mut c);
        for row in 0..strip.h as usize {
            let src = row * strip.w as usize * 2;
            let dst = ((strip.y as usize + row) * WIDTH as usize + strip.x as usize) * 2;
            out[dst..dst + strip.w as usize * 2]
                .copy_from_slice(&buf[src..src + strip.w as usize * 2]);
        }
    }
    out
}

/// RGB565 big-endian to RGB888.
pub fn to_rgb8(rgb565: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgb565.len() / 2 * 3);
    for p in rgb565.as_chunks::<2>().0 {
        let v = u16::from_be_bytes([p[0], p[1]]);
        let (r, g, b) = ((v >> 11) & 31, (v >> 5) & 63, v & 31);
        out.push(((r << 3) | (r >> 2)) as u8);
        out.push(((g << 2) | (g >> 4)) as u8);
        out.push(((b << 3) | (b >> 2)) as u8);
    }
    out
}

/// Encodes RGB565 pixels as a PNG, enlarged `scale` times with nearest-neighbour.
pub fn to_png(rgb565: &[u8], scale: u32) -> Vec<u8> {
    let rgb = to_rgb8(rgb565);
    let (w, h) = (WIDTH as u32, HEIGHT as u32);
    let data = if scale <= 1 {
        rgb
    } else {
        let mut big = Vec::with_capacity(rgb.len() * (scale * scale) as usize);
        for y in 0..h * scale {
            for x in 0..w * scale {
                let i = ((y / scale) * w + x / scale) as usize * 3;
                big.extend_from_slice(&rgb[i..i + 3]);
            }
        }
        big
    };
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w * scale.max(1), h * scale.max(1));
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().expect("png header into a Vec");
        wr.write_image_data(&data).expect("png data into a Vec");
    }
    out
}

/// Decodes a PNG back to RGB888 (for snapshot comparison).
pub fn decode_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let dec = png::Decoder::new(bytes);
    let mut reader = dec.read_info().ok()?;
    let mut buf = std::vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    Some((info.width, info.height, buf))
}

// ---- scripted screens ------------------------------------------------------------------------

/// Sends a key press.
pub fn key(ui: &mut Ui, node: &mut FakeNode, b: u8, now: u32) {
    if let Some(k) = Key::from_keyboard_byte(b) {
        ui.input(InputEvent::Key(k), node, now);
    }
}

/// Types a string, one key per byte.
pub fn type_str(ui: &mut Ui, node: &mut FakeNode, s: &str, now: u32) {
    for b in s.bytes() {
        key(ui, node, b, now);
    }
}

/// Moves the trackball by whole steps.
pub fn ball(ui: &mut Ui, node: &mut FakeNode, dx: i8, dy: i8, now: u32) {
    ui.input(InputEvent::Ball { dx, dy }, node, now);
}

/// Sends one touch sample.
pub fn touch(ui: &mut Ui, node: &mut FakeNode, x: u16, y: u16, phase: TouchPhase, now: u32) {
    ui.input(InputEvent::Touch { x, y, phase }, node, now);
}

/// A tap: `Down` at `now`, `Up` `hold_ms` later at the same point.
pub fn tap_for(ui: &mut Ui, node: &mut FakeNode, x: u16, y: u16, now: u32, hold_ms: u32) {
    touch(ui, node, x, y, TouchPhase::Down, now);
    touch(ui, node, x, y, TouchPhase::Up, now + hold_ms);
}

/// A quick tap (80 ms).
pub fn tap(ui: &mut Ui, node: &mut FakeNode, x: u16, y: u16, now: u32) {
    tap_for(ui, node, x, y, now, 80);
}

/// A drag from `from` to `to` over `ms`: `Down`, `Move`s of at most 24 px each, then `Up` at `to`.
pub fn drag(ui: &mut Ui, node: &mut FakeNode, from: (u16, u16), to: (u16, u16), now: u32, ms: u32) {
    touch(ui, node, from.0, from.1, TouchPhase::Down, now);
    let (dx, dy) = (to.0 as i32 - from.0 as i32, to.1 as i32 - from.1 as i32);
    let steps = (dx.abs().max(dy.abs()) as u32).div_ceil(24).max(1);
    for i in 1..=steps {
        let f = |a: u16, d: i32| (a as i32 + d * i as i32 / steps as i32) as u16;
        let phase = if i == steps {
            TouchPhase::Up
        } else {
            TouchPhase::Move
        };
        touch(
            ui,
            node,
            f(from.0, dx),
            f(from.1, dy),
            phase,
            now + ms * i / steps,
        );
    }
}

/// The sample node with a chat with Bj\u{f6}rn that spans ten days (a message 9 days ago, two 3
/// days ago, yesterday's, and two today), for the day dividers.
pub fn multi_day_node() -> FakeNode {
    let mut n = FakeNode::sample();
    let bjorn = ConvId::Dm(prefix(3));
    let day = 86_400;
    let hop = Route::Flood { hops: 1 };
    n.push_in(
        bjorn,
        "Bj\u{f6}rn",
        "Back from the coast.",
        SAMPLE_NOW - 9 * day,
        hop,
        Some(4),
    );
    n.push_out(
        bjorn,
        "Welcome back!",
        SAMPLE_NOW - 9 * day + 300,
        Delivery::Acked,
        false,
    );
    n.push_in(
        bjorn,
        "Bj\u{f6}rn",
        "Ridge walk Saturday?",
        SAMPLE_NOW - 3 * day,
        hop,
        Some(6),
    );
    n.push_out(
        bjorn,
        "Count me in",
        SAMPLE_NOW - 3 * day + 60,
        Delivery::Acked,
        false,
    );
    n.push_in(
        bjorn,
        "Bj\u{f6}rn",
        "Meet at the gate at 8.",
        SAMPLE_NOW - day,
        hop,
        Some(5),
    );
    n.push_out(
        bjorn,
        "See you there",
        SAMPLE_NOW - 600,
        Delivery::Sent,
        false,
    );
    n.push_in(
        bjorn,
        "Bj\u{f6}rn",
        "Bring water.",
        SAMPLE_NOW - 300,
        hop,
        Some(5),
    );
    n.refresh_for_test();
    n
}

/// Opens the chat with Bj\u{f6}rn from the Contacts list (third contact).
pub fn open_bjorn(ui: &mut Ui, n: &mut FakeNode, now: u32) {
    key(ui, n, b'o', now);
    ball(ui, n, 0, 1, now);
    ball(ui, n, 0, 1, now);
    key(ui, n, 13, now);
}

/// The Settings page `downs` rows down the menu (0 Device, 1 Radio), opened.
pub fn settings_page(n: &mut FakeNode, downs: usize, now: u32) -> Ui {
    let mut ui = booted(n);
    key(&mut ui, n, b'e', now);
    for _ in 0..downs {
        ball(&mut ui, n, 0, 1, now);
    }
    key(&mut ui, n, 13, now);
    ui
}

/// A synced UI over a node with the boot splash already gone: the starting point of most
/// scenarios.
pub fn booted(node: &mut FakeNode) -> Ui {
    let mut ui = Ui::new();
    ui.sync(node, 1000);
    ui.skip_splash();
    ui
}

/// Every named screen state of the COARSE UI, built by driving the UI like a user would.
pub fn scenarios() -> Vec<(&'static str, Ui)> {
    let mut out: Vec<(&'static str, Ui)> = Vec::new();
    let t = 2000;

    // The boot splash, with the version the node reported.
    out.push(("splash", {
        let mut n = FakeNode::starting();
        let mut ui = Ui::new();
        ui.sync(&mut n, 10);
        ui
    }));
    // Loading: nothing synced yet.
    out.push(("chats-loading", {
        let mut ui = Ui::new();
        ui.skip_splash();
        ui.input(InputEvent::Key(Key::Char(b'c')), &mut FakeNode::empty(), 10);
        ui
    }));

    // Home.
    let mut n = FakeNode::sample();
    out.push(("home", booted(&mut n)));
    {
        let mut ui = booted(&mut n);
        ball(&mut ui, &mut n, 1, 0, t);
        ball(&mut ui, &mut n, 0, 1, t);
        out.push(("home-focus-storage", ui));
        let mut ui = booted(&mut n);
        ball(&mut ui, &mut n, 0, 1, t);
        ball(&mut ui, &mut n, 0, 1, t);
        out.push(("home-focus-strip", ui));
        let mut ui = booted(&mut n);
        ball(&mut ui, &mut n, 0, 1, t);
        ball(&mut ui, &mut n, 0, 1, t);
        ball(&mut ui, &mut n, 0, 1, t);
        ball(&mut ui, &mut n, 0, 1, t);
        out.push(("home-focus-strip-channel", ui));
        let mut ui = booted(&mut n);
        ball(&mut ui, &mut n, 0, 1, t);
        ball(&mut ui, &mut n, 0, 1, t);
        ball(&mut ui, &mut n, 0, 1, t);
        type_str(&mut ui, &mut n, "On my way, save me a seat", t);
        out.push(("home-quick-reply", ui));
    }
    let mut ns = FakeNode::starting();
    out.push(("home-radio-starting", booted(&mut ns)));
    let mut nf = FakeNode::radio_fault();
    out.push(("home-radio-error", booted(&mut nf)));
    let mut ne = FakeNode::empty();
    out.push(("home-no-clock-no-battery", booted(&mut ne)));

    // Chats.
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    out.push(("chats", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    out.push(("chats-focus-third", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    type_str(&mut ui, &mut n, "am", t);
    out.push(("chats-filter", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    type_str(&mut ui, &mut n, "zzz", t);
    out.push(("chats-filter-no-match", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    type_str(&mut ui, &mut n, "..", t);
    out.push(("chats-channels", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    ball(&mut ui, &mut n, 0, -1, t);
    ball(&mut ui, &mut n, 1, 0, t);
    out.push(("chats-pills-focus", ui));
    let mut ui = booted(&mut ne);
    key(&mut ui, &mut ne, b'c', t);
    out.push(("chats-empty", ui));

    // Contacts.
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'o', t);
    out.push(("contacts", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'o', t);
    for _ in 0..7 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("contacts-scrolled", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'o', t);
    key(&mut ui, &mut n, b'.', t);
    out.push(("contacts-repeaters", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'o', t);
    key(&mut ui, &mut n, 13, t); // Hopper-rpt: a repeater, so details
    out.push(("contacts-details-sheet", ui));
    let mut ui = booted(&mut ne);
    key(&mut ui, &mut ne, b'o', t);
    out.push(("contacts-empty", ui));

    // Apps.
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'a', t);
    out.push(("apps", ui));

    // Radio.
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'r', t);
    out.push(("radio", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'r', t);
    key(&mut ui, &mut n, 13, t);
    out.push(("radio-advert-sheet", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'r', t);
    key(&mut ui, &mut n, b'p', t);
    out.push(("radio-packets", ui));
    let mut ui = booted(&mut ne);
    key(&mut ui, &mut ne, b'r', t);
    key(&mut ui, &mut ne, b'p', t);
    out.push(("radio-packets-empty", ui));
    let mut ui = booted(&mut ns);
    key(&mut ui, &mut ns, b'r', t);
    out.push(("radio-starting", ui));

    // Settings.
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'e', t);
    out.push(("settings", ui));
    for (name, downs) in [
        ("settings-device", 0),
        ("settings-radio", 1),
        ("settings-bluetooth", 2),
        ("settings-keys", 4),
    ] {
        let mut ui = booted(&mut n);
        key(&mut ui, &mut n, b'e', t);
        for _ in 0..downs {
            ball(&mut ui, &mut n, 0, 1, t);
        }
        key(&mut ui, &mut n, 13, t);
        out.push((name, ui));
    }
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'e', t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-bluetooth-pin-revealed", ui));
    // The GPS rows of the Device page: a fix (at the NMEA 0183 example position, not anyone's
    // real place), searching after a fix, off, and no module found.
    for (name, gps) in [
        (
            "settings-device-gps-fix",
            GpsStatus {
                found: true,
                on: true,
                fix: true,
                sats: 9,
                position_e6: Some((48_117_300, 11_516_667)),
                alt_m: Some(545),
            },
        ),
        (
            "settings-device-gps-searching",
            GpsStatus {
                found: true,
                on: true,
                fix: false,
                sats: 3,
                position_e6: Some((-33_854_667, 151_209_300)),
                alt_m: Some(12),
            },
        ),
        (
            "settings-device-gps-off",
            GpsStatus {
                found: true,
                ..GpsStatus::default()
            },
        ),
        ("settings-device-gps-not-found", GpsStatus::default()),
    ] {
        let mut ng = FakeNode::sample();
        ng.status.gps = Some(gps);
        let mut ui = booted(&mut ng);
        key(&mut ui, &mut ng, b'e', t);
        key(&mut ui, &mut ng, 13, t);
        out.push((name, ui));
    }
    settings_scenarios(&mut out);

    // Chats opened.
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    key(&mut ui, &mut n, 13, t);
    out.push(("chat-dm", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "On my way, save me a seat", t);
    out.push(("chat-dm-compose", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("chat-channel", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("chat-failed", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    key(&mut ui, &mut n, 13, t); // Details sheet on the failed message
    out.push(("chat-failed-details-sheet", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, &"x".repeat(170), t);
    out.push(("chat-too-long", ui));
    // Scrolled up, new message arrives: the pill.
    let mut n2 = FakeNode::sample();
    let mut ui = booted(&mut n2);
    key(&mut ui, &mut n2, b'c', t);
    key(&mut ui, &mut n2, 13, t);
    for _ in 0..3 {
        ball(&mut ui, &mut n2, 0, -1, t);
    }
    n2.arrive(
        ConvId::Dm(prefix(2)),
        "Am\u{e9}lie",
        "Found a table by the window",
        SAMPLE_NOW + 30,
    );
    n2.arrive(
        ConvId::Dm(prefix(2)),
        "Am\u{e9}lie",
        "Order for you?",
        SAMPLE_NOW + 40,
    );
    ui.sync(&mut n2, t + 100);
    out.push(("chat-new-pill", ui));
    // Empty conversation.
    let mut n3 = FakeNode::sample();
    let mut ui = booted(&mut n3);
    key(&mut ui, &mut n3, b'o', t);
    for _ in 0..6 {
        ball(&mut ui, &mut n3, 0, 1, t);
    }
    key(&mut ui, &mut n3, 13, t); // Renee: companion without history
    out.push(("chat-empty", ui));
    // Day dividers: a chat over ten days, with and without a clock.
    let mut nd = multi_day_node();
    let mut ui = booted(&mut nd);
    open_bjorn(&mut ui, &mut nd, t);
    out.push(("chat-day-dividers", ui));
    let mut ui = booted(&mut nd);
    open_bjorn(&mut ui, &mut nd, t);
    for _ in 0..8 {
        ball(&mut ui, &mut nd, 0, -1, t);
    }
    out.push(("chat-day-dividers-scrolled", ui));
    let mut nd = multi_day_node();
    nd.status.clock = None;
    let mut ui = booted(&mut nd);
    open_bjorn(&mut ui, &mut nd, t);
    out.push(("chat-day-dividers-no-clock", ui));

    // The battery field at 100 % (charging) and at a low value.
    for (name, mv, percent, charging) in [
        ("home-battery-full", 4_180, 100, Some(true)),
        ("home-battery-low", 3_420, 7, Some(false)),
    ] {
        let mut nb = FakeNode::sample();
        nb.status.battery = Some(Battery {
            mv,
            percent,
            charging,
        });
        out.push((name, booted(&mut nb)));
    }
    // Toast while on Home.
    let mut n4 = FakeNode::sample();
    let mut ui = booted(&mut n4);
    n4.arrive(
        ConvId::Dm(prefix(3)),
        "Bj\u{f6}rn",
        "Are you still up for the ridge walk on Saturday?",
        SAMPLE_NOW + 5,
    );
    ui.sync(&mut n4, t);
    out.push(("home-toast", ui));
    storage_scenarios(&mut out);
    out
}

/// The settings editors, their confirmation sheets, the restart question and a refusal.
fn settings_scenarios(out: &mut Vec<(&'static str, Ui)>) {
    let t = 2000;
    // The name editor, then its sheet.
    let mut n = FakeNode::sample();
    let mut ui = settings_page(&mut n, 0, t);
    key(&mut ui, &mut n, 13, t);
    for _ in 0..7 {
        key(&mut ui, &mut n, 8, t);
    }
    type_str(&mut ui, &mut n, "Trail Deck", t);
    out.push(("settings-name-editor", ui));
    let mut ui = settings_page(&mut n, 0, t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "-2", t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-name-confirm", ui));
    // A name the node refuses.
    let mut ui = settings_page(&mut n, 0, t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, ":x", t);
    key(&mut ui, &mut n, 13, t);
    key(&mut ui, &mut n, 13, t);
    ui.sync(&mut n, t + 10);
    out.push(("settings-name-refused", ui));
    // A name with a character the keyboard cannot type: the editor says it will be dropped.
    let mut n2 = FakeNode::sample();
    n2.status.name = Name::new();
    let _ = n2.status.name.push_str("Zo\u{eb} Deck");
    let mut ui = settings_page(&mut n2, 0, t);
    key(&mut ui, &mut n2, 13, t);
    out.push(("settings-name-untypeable", ui));
    // The preset list, then its sheet (on Cancel, the default), the restart question once the
    // node saved it for the next boot, and the Radio page after "Later".
    for (name, stage) in [
        ("settings-preset-list", 1),
        ("settings-preset-confirm", 2),
        ("settings-restart-sheet", 3),
        ("settings-radio-restart-pending", 4),
    ] {
        let mut n = FakeNode::sample();
        let mut ui = settings_page(&mut n, 1, t);
        if stage >= 1 {
            key(&mut ui, &mut n, 13, t);
        }
        if stage >= 2 {
            key(&mut ui, &mut n, b'e', t);
            key(&mut ui, &mut n, 13, t);
        }
        if stage >= 3 {
            ball(&mut ui, &mut n, 0, -1, t);
            key(&mut ui, &mut n, 13, t);
            ui.sync(&mut n, t + 10);
        }
        if stage >= 4 {
            ball(&mut ui, &mut n, 0, 1, t + 20);
            key(&mut ui, &mut n, 13, t + 20);
        }
        out.push((name, ui));
    }
    // The TX power stepper and its sheet.
    let mut n = FakeNode::sample();
    let mut ui = settings_page(&mut n, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    for _ in 0..5 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("settings-tx-editor", ui));
    let mut ui = settings_page(&mut n, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    for _ in 0..5 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-tx-confirm", ui));
    // A node that does not allow editing keeps the read-only pages.
    let mut n = FakeNode::sample();
    n.limits = None;
    out.push(("settings-radio-read-only", settings_page(&mut n, 1, t)));
}

/// A synced UI on the Storage screen of a node whose card is in `state` (the node's other
/// storage numbers are those of [`FakeNode::with_card`]).
pub fn storage_screen(
    state: StorageState,
    edit: impl FnOnce(&mut StorageStatus),
) -> (FakeNode, Ui) {
    let mut n = FakeNode::with_card();
    n.set_storage(|s| s.state = StorageState::NoCard);
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b's', 2000);
    n.set_storage(|s| {
        s.state = state;
        edit(s);
    });
    ui.sync(&mut n, 2100);
    (n, ui)
}

/// A UI showing the passphrase page of a backup that was just started.
pub fn passphrase_page() -> (FakeNode, Ui) {
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |_| {});
    key(&mut ui, &mut n, 13, 3000); // Back up now
    (n, ui)
}

fn storage_scenarios(out: &mut Vec<(&'static str, Ui)>) {
    let t = 2000;
    // The Storage tile follows the card.
    let mut n = FakeNode::with_card();
    n.set_storage(|s| {
        s.warn = true;
        s.free_mb = 2_900;
    });
    out.push(("home-storage-warn", booted(&mut n)));
    let mut n = FakeNode::with_card();
    n.set_storage(|s| s.damaged = true);
    out.push(("home-storage-damaged", booted(&mut n)));
    let mut n = FakeNode::with_card();
    n.set_storage(|s| {
        s.state = StorageState::Working {
            what: StorageJob::Backup,
            pct: 42,
        }
    });
    out.push(("home-storage-working", booted(&mut n)));

    // The Storage screen in each state.
    let screens: [(&'static str, StorageState); 9] = [
        ("storage-no-card", StorageState::NoCard),
        ("storage-starting", StorageState::Starting),
        ("storage-first-use", StorageState::NeedsConsent),
        ("storage-ready", StorageState::Ready),
        ("storage-lost", StorageState::Lost),
        (
            "storage-not-fat",
            StorageState::NotReadable(NotReadable::NotFat),
        ),
        (
            "storage-card-error",
            StorageState::NotReadable(NotReadable::CardError),
        ),
        (
            "storage-header-damaged",
            StorageState::NotReadable(NotReadable::HeaderDamaged),
        ),
        (
            "storage-rolled-back",
            StorageState::NotReadable(NotReadable::RolledBack),
        ),
    ];
    for (name, state) in screens {
        out.push((name, storage_screen(state, |_| {}).1));
    }
    out.push((
        "storage-working",
        storage_screen(
            StorageState::Working {
                what: StorageJob::Backup,
                pct: 63,
            },
            |_| {},
        )
        .1,
    ));
    out.push((
        "storage-warn-full",
        storage_screen(StorageState::Ready, |s| {
            s.warn = true;
            s.free_mb = 2_900;
        })
        .1,
    ));
    out.push((
        "storage-damaged",
        storage_screen(StorageState::Ready, |s| s.damaged = true).1,
    ));
    out.push((
        "storage-rolled-back-rebuilt",
        storage_screen(StorageState::NotReadable(NotReadable::RolledBack), |s| {
            s.rebuilt = true
        })
        .1,
    ));
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |_| {});
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t); // Include node key
    out.push(("storage-include-key", ui));
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |s| s.other_ids = 2);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    out.push(("storage-other-identities", ui));
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |s| s.other_ids = 2);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("storage-delete-old-dialog", ui));
    // The overflow setting on, the row focused.
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |_| {});
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("storage-overflow-on", ui));

    // Dialogs over Home.
    let dialogs: [(&'static str, StorageState); 4] = [
        ("dialog-first-use", StorageState::NeedsConsent),
        (
            "dialog-rolled-back",
            StorageState::NotReadable(NotReadable::RolledBack),
        ),
        (
            "dialog-not-fat",
            StorageState::NotReadable(NotReadable::NotFat),
        ),
        ("dialog-card-lost", StorageState::Lost),
    ];
    for (name, state) in dialogs {
        let mut n = FakeNode::with_card();
        let mut ui = booted(&mut n);
        n.set_storage(|s| s.state = state);
        ui.sync(&mut n, t);
        out.push((name, ui));
    }
    let mut n = FakeNode::with_card();
    let mut ui = booted(&mut n);
    n.set_storage(|s| {
        s.state = StorageState::NotReadable(NotReadable::RolledBack);
        s.rebuilt = true;
    });
    ui.sync(&mut n, t);
    out.push(("dialog-rolled-back-rebuilt", ui));

    // The passphrase page.
    let (_n, ui) = passphrase_page();
    out.push(("passphrase-show", ui));
    let (mut n, mut ui) = passphrase_page();
    key(&mut ui, &mut n, 13, 4000);
    type_str(&mut ui, &mut n, "umbr", 4000);
    out.push(("passphrase-confirm-word-3", ui));
    let (mut n, mut ui) = passphrase_page();
    key(&mut ui, &mut n, 13, 4000);
    type_str(&mut ui, &mut n, "wrong", 4000);
    key(&mut ui, &mut n, 13, 4000);
    out.push(("passphrase-confirm-wrong", ui));
    let (mut n, mut ui) = passphrase_page();
    key(&mut ui, &mut n, 13, 4000);
    type_str(&mut ui, &mut n, "umbrella", 4000);
    key(&mut ui, &mut n, 13, 4000);
    out.push(("passphrase-confirm-word-7", ui));
    let (mut n, mut ui) = passphrase_page();
    key(&mut ui, &mut n, 8, 4000); // Back: the abort question
    out.push(("passphrase-abort-dialog", ui));
}

/// Renders every scenario into `dir` as `<name>.png` (1x) and `<name>@3x.png` when `big`.
pub fn write_all(dir: &std::path::Path, big: bool) -> std::io::Result<Vec<String>> {
    std::fs::create_dir_all(dir)?;
    let mut names = Vec::new();
    for (name, ui) in scenarios() {
        let px = render_full(&ui);
        std::fs::write(dir.join(std::format!("{name}.png")), to_png(&px, 1))?;
        if big {
            std::fs::write(dir.join(std::format!("{name}@3x.png")), to_png(&px, 3))?;
        }
        names.push(String::from(name));
    }
    Ok(names)
}
