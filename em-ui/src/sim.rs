//! Host simulator: a fake node with realistic data, scripted screens, and PNG rendering.
//! No window system: every screen is rendered to a buffer and written as a PNG.

use std::collections::VecDeque;
use std::string::String;
use std::vec::Vec;

use crate::app::Ui;
use crate::app::app_page::{AppEnd, EndCause, Shown};
use crate::canvas::Canvas;
use crate::dirty::{DirtyList, StripPlan};
use crate::geom::{HEIGHT, Rect, WIDTH};
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::*;
use crate::screens::settings::{Entry, Kind, Page};
use crate::update::*;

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
    /// What [`UiNode::message_detail`] returns, by message.
    pub details: Vec<(MsgId, MsgDetail)>,
    /// Messages sent again as they were.
    pub resent: Vec<MsgId>,
    /// Messages a trace was asked for.
    pub traced: Vec<MsgId>,
    /// Adverts requested.
    pub adverts: Vec<AdvertKind>,
    /// Card state; edit through [`FakeNode::set_storage`] so the revision moves.
    pub storage: StorageStatus,
    /// Storage commands received, oldest first.
    pub storage_cmds: Vec<StorageCommand>,
    /// The card's folders, for [`StorageCommand::ListFolder`]; a folder not in it is damaged.
    pub folders: Vec<(FolderId, Result<FolderRows, FolderError>)>,
    /// The list that waits for the UI to take it.
    pub folder_out: Option<FolderList>,
    /// The list of a request that is not answered yet, while `folder_hold` is set.
    pub folder_held: Option<FolderList>,
    /// Keeps the answer to the next `ListFolder` back until [`FakeNode::release_folder`].
    pub folder_hold: bool,
    /// Refuses every storage command with this error, when set.
    pub storage_error: Option<StorageError>,
    /// The card goes on writing a backup after the command to delete it, as on the device.
    pub delete_later: bool,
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
    /// Offers the generic settings ([`UiNode::setting`]); false: only the older
    /// [`UiNode::settings_command`].
    pub generic: bool,
    /// The generic settings' values (the name, radio and TX power come from `status`).
    pub values: Vec<(SettingId, SettingValue)>,
    /// Values saved for the next restart.
    pub pending: Vec<(SettingId, SettingValue)>,
    /// Settings this node does not have (their rows are hidden).
    pub missing: Vec<SettingId>,
    /// The node refuses changes of this setting with these words.
    pub refuse: Option<(SettingId, &'static str)>,
    /// Every accepted generic change, oldest first.
    pub set_log: Vec<(SettingId, SettingValue)>,
    /// List changes received: (added, key).
    pub list_log: Vec<(bool, KeyPrefix)>,
    /// Results waiting for the UI.
    pub setting_results: VecDeque<SettingResult>,
    /// [`UiNode::settings_rev`].
    pub settings_rev: u32,
    /// [`UiNode::preview_brightness`] calls, oldest first.
    pub previews: Vec<Option<u8>>,
    /// What [`UiNode::system_info`] returns (`None`: the node has no System info app).
    pub system: Option<SystemInfo>,
    /// How many times [`UiNode::system_info`] was called (for tests).
    pub system_reads: core::cell::Cell<u32>,
    /// What [`UiNode::update_view`] returns (`None`: the node has no update flow). Edit through
    /// [`FakeNode::set_update`] so the revision moves.
    pub update: Option<UpdateView>,
    /// Update commands received, oldest first.
    pub update_cmds: Vec<UpdateCmd>,
    /// Refuses every update command with this error, when set.
    pub update_error: Option<UpdateErr>,
    /// The apps of the card, behind the real state machine.
    #[cfg(feature = "apps")]
    pub shelf: crate::sim_shelf::SimShelf,
    /// The node opens apps from a card (off: the Apps list is as it was without the feature).
    #[cfg(feature = "apps")]
    pub shelf_on: bool,
    /// The sample tones asked for with a new volume, by level.
    pub samples: Vec<i32>,
    /// There is no memory for one.
    pub no_sample: bool,
    /// Settings that cannot be used now, and why.
    pub off_now: Vec<(SettingId, &'static str)>,
    /// Full keys of contacts by 6-byte prefix; a contact without an entry has the key made of its
    /// 8 shown bytes, repeated.
    #[cfg(feature = "apps")]
    pub keys: Vec<([u8; 6], [u8; 32])>,
    /// What makes a channel's tag besides its index and name (its secret, in the real node).
    #[cfg(feature = "apps")]
    pub salts: Vec<(u8, u8)>,
    /// Messages of apps that wait for the mesh step: the message, the recipient, the text.
    #[cfg(feature = "apps")]
    pub bound_pending: Vec<(MsgId, crate::model::SendTarget, String)>,
    /// What went on air for apps, oldest first.
    #[cfg(feature = "apps")]
    pub on_air: Vec<(crate::model::SendTarget, String)>,
    next_id: u32,
}

/// The TX power range of the sample node (an SX1262 board).
pub const SAMPLE_LIMITS: SettingsLimits = SettingsLimits {
    tx_min_dbm: -9,
    tx_max_dbm: 22,
};

/// What the sample T-Deck says about itself: a 1.37 MiB image in a 3 MiB slot, a 144 KiB
/// internal heap, 8 MiB of PSRAM and a main stack with room to spare.
pub fn sample_system() -> SystemInfo {
    SystemInfo {
        slot: text("ota_0"),
        image_bytes: Some(1_433_600),
        slot_bytes: Some(3 << 20),
        static_ram: Some(150_016),
        heap_internal: Some(HeapUse {
            size: 147_456,
            used: 61_440,
        }),
        heap_psram: Some(HeapUse {
            size: 8 << 20,
            used: 2_359_296,
        }),
        stack: Some(StackUse {
            size: 148_000,
            min_free: 90_112,
        }),
        reset_reason: text("Power on"),
    }
}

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
                source: BatterySource::Cell,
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
            details: Vec::new(),
            resent: Vec::new(),
            traced: Vec::new(),
            adverts: Vec::new(),
            storage: StorageStatus::default(),
            storage_cmds: Vec::new(),
            folders: Vec::new(),
            folder_out: None,
            folder_held: None,
            folder_hold: false,
            storage_error: None,
            delete_later: false,
            pending_passphrase: None,
            packets: Vec::new(),
            limits: Some(SAMPLE_LIMITS),
            settings_cmds: Vec::new(),
            settings_error: None,
            generic: true,
            values: sample_values(),
            pending: Vec::new(),
            missing: alloc_missing(),
            refuse: None,
            set_log: Vec::new(),
            list_log: Vec::new(),
            setting_results: VecDeque::new(),
            settings_rev: 1,
            previews: Vec::new(),
            system: None,
            system_reads: core::cell::Cell::new(0),
            update: None,
            update_cmds: Vec::new(),
            update_error: None,
            #[cfg(feature = "apps")]
            shelf: crate::sim_shelf::SimShelf::new(),
            #[cfg(feature = "apps")]
            shelf_on: false,
            samples: Vec::new(),
            no_sample: false,
            off_now: Vec::new(),
            #[cfg(feature = "apps")]
            keys: Vec::new(),
            #[cfg(feature = "apps")]
            salts: Vec::new(),
            #[cfg(feature = "apps")]
            bound_pending: Vec::new(),
            #[cfg(feature = "apps")]
            on_air: Vec::new(),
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

    /// The sample node with an update flow in the idle state.
    pub fn with_update() -> Self {
        let mut n = Self::sample();
        n.update = Some(UpdateView::idle("0.9.2"));
        n
    }

    /// Edits the update view and moves its revision.
    pub fn set_update(&mut self, f: impl FnOnce(&mut UpdateView)) {
        if let Some(v) = self.update.as_mut() {
            f(v);
            v.rev = v.rev.wrapping_add(1);
        }
    }

    /// A node with a few DMs, channels, long and Latin-1 names, unread counts, failed and
    /// acknowledged messages.
    pub fn sample() -> Self {
        let mut n = Self::empty();
        n.system = Some(sample_system());
        n.status.clock = Some(SAMPLE_NOW);
        n.status.battery = Some(Battery {
            mv: 4012,
            percent: 87,
            charging: Some(false),
            source: BatterySource::Cell,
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

    /// The full key of the contact with this 6-byte prefix at `shown` (8 bytes).
    #[cfg(feature = "apps")]
    fn key_of(&self, prefix: [u8; 6], shown: [u8; 8]) -> [u8; 32] {
        if let Some((_, k)) = self.keys.iter().find(|(p, _)| *p == prefix) {
            return *k;
        }
        let mut k = [0u8; 32];
        for (i, b) in k.iter_mut().enumerate() {
            *b = shown[i % 8];
        }
        k[..6].copy_from_slice(&prefix);
        k
    }

    /// The recipient behind `conv` as the live tables say: one contact with the prefix, or the
    /// channel.
    #[cfg(feature = "apps")]
    pub fn mesh_target(&self, conv: ConvId) -> Option<crate::model::SendTarget> {
        use crate::model::{ConvKind, SendTarget};
        match conv {
            ConvId::Dm(p) => {
                let mut same = self.contacts.iter().filter(|c| c.prefix == p);
                let c = same.next()?;
                if same.next().is_some() {
                    return None;
                }
                Some(SendTarget {
                    conv,
                    kind: ConvKind::Dm(c.kind),
                    name: c.name.clone(),
                    bind: self.key_of(p, c.key_prefix8),
                })
            }
            ConvId::Channel(i) => {
                let c = self.channels.iter().find(|c| c.idx == i)?;
                let salt = self.salts.iter().find(|(s, _)| *s == i).map_or(0, |s| s.1);
                // A stand-in for the SHA-256 of the secret and the name: it moves with both.
                let mut bind = [0u8; 32];
                let mut h: u32 = 0x811C_9DC5 ^ u32::from(salt) ^ (u32::from(i) << 8);
                for (n, b) in bind.iter_mut().enumerate() {
                    let ch = c
                        .name
                        .as_bytes()
                        .get(n % c.name.len().max(1))
                        .copied()
                        .unwrap_or(0);
                    h = (h ^ u32::from(ch) ^ n as u32).wrapping_mul(0x0100_0193);
                    *b = (h >> 24) as u8;
                }
                Some(SendTarget {
                    conv,
                    kind: ConvKind::Channel(c.kind),
                    name: c.name.clone(),
                    bind,
                })
            }
        }
    }

    /// The mesh step: right before a message of an app goes out, the live tables must still hold
    /// exactly the recipient. Otherwise the message fails and nothing goes on air.
    #[cfg(feature = "apps")]
    pub fn mesh_step(&mut self) {
        for (id, to, body) in core::mem::take(&mut self.bound_pending) {
            let ok = self.mesh_target(to.conv).as_ref() == Some(&to)
                && body.len() <= self.max_text_bytes(to.conv);
            if let Some(m) = self.msgs.iter_mut().find(|m| m.id == id) {
                m.delivery = Some(if ok { Delivery::Sent } else { Delivery::Failed });
            }
            if ok {
                self.on_air.push((to, body));
            }
            self.revs.messages += 1;
        }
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
            via_app: false,
            other_channel: false,
            #[cfg(feature = "apps")]
            by_card_app: false,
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
            via_app: false,
            other_channel: false,
            #[cfg(feature = "apps")]
            by_card_app: false,
        })
    }

    /// Adds an own message that was typed in the phone app.
    pub fn push_out_via_app(
        &mut self,
        conv: ConvId,
        body: &str,
        time: u32,
        delivery: Delivery,
        flood: bool,
    ) -> MsgId {
        let id = self.push_out(conv, body, time, delivery, flood);
        if let Some(m) = self.msgs.iter_mut().find(|m| m.id == id) {
            m.via_app = true;
        }
        self.rebuild_convs_keep_unread(conv, false);
        self.events.push_back(NodeEvent::NewMessage { conv, id });
        id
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
                full: false,
                backup_full: false,
                rebuilt: false,
            };
        });
        n
    }

    /// Delivers the held answer to a `ListFolder`.
    pub fn release_folder(&mut self) {
        if let Some(l) = self.folder_held.take() {
            self.folder_out = Some(l);
            self.set_storage(|_| {});
        }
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

    /// The value of a generic setting as the node holds it now.
    pub fn value_of(&self, id: SettingId) -> Option<SettingValue> {
        match id {
            SettingId::Name => Some(SettingValue::Text(self.status.name.clone())),
            SettingId::Radio => Some(SettingValue::Radio(RadioParams {
                freq_khz: self.status.radio.freq_khz,
                bw_hz: self.status.radio.bw_hz,
                sf: self.status.radio.sf,
                cr: self.status.radio.cr,
            })),
            SettingId::TxPower => Some(SettingValue::Int(i32::from(self.status.radio.tx_dbm))),
            SettingId::BlePin => Some(SettingValue::Pin(self.status.ble.pin.unwrap_or(0))),
            _ => self
                .values
                .iter()
                .find(|(i, _)| *i == id)
                .map(|(_, v)| v.clone()),
        }
    }

    /// Sets a generic setting's value directly (as the phone app or the CLI would) and moves the
    /// settings revision.
    pub fn put(&mut self, id: SettingId, v: SettingValue) {
        match self.values.iter_mut().find(|(i, _)| *i == id) {
            Some(e) => e.1 = v,
            None => self.values.push((id, v)),
        }
        self.settings_rev += 1;
    }

    /// The pending value of `id`, if one waits for a restart.
    pub fn pending_of(&self, id: SettingId) -> Option<&SettingValue> {
        self.pending.iter().find(|(i, _)| *i == id).map(|(_, v)| v)
    }

    fn desc_of(&self, id: SettingId) -> SettingDesc {
        let mut d = id.base_desc();
        if id == SettingId::TxPower {
            d.kind = SettingKind::Int(IntSpec {
                min: i32::from(SAMPLE_LIMITS.tx_min_dbm),
                max: i32::from(SAMPLE_LIMITS.tx_max_dbm),
                step: 1,
                coarse: 0,
                unit: "dBm",
                special: &[],
                log_steps: &[],
            });
        }
        if let Some((_, why)) = self.off_now.iter().find(|(i, _)| *i == id) {
            d.supported = false;
            d.reason = why;
        }
        d
    }

    fn int_of(&self, id: SettingId) -> i32 {
        match self.value_of(id) {
            Some(SettingValue::Int(v)) => v,
            _ => 0,
        }
    }

    fn display_of(&self) -> DisplayPrefs {
        DisplayPrefs {
            screen_off_s: self.int_of(SettingId::ScreenTimeout).clamp(5, 300) as u16,
            brightness_pct: self.int_of(SettingId::Brightness).clamp(10, 100) as u8,
            wake_on_message: !matches!(
                self.value_of(SettingId::WakeOnMessage),
                Some(SettingValue::Bool(false))
            ),
        }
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

    /// The contacts or the channels were changed from outside.
    pub fn tables_moved(&mut self) {
        self.revs.contacts += 1;
        self.revs.channels += 1;
    }

    fn refresh_counts(&mut self) {
        self.status.unread_total = self.convs.iter().map(|c| c.unread).sum();
        self.revs.status += 1;
        self.revs.contacts += 1;
        self.revs.channels += 1;
        self.revs.convs += 1;
    }
}

/// Settings the sample board lacks: no switchable front end, so no FEM gain row.
fn alloc_missing() -> Vec<SettingId> {
    std::vec![SettingId::FemRxGain]
}

fn txt(s: &str) -> SettingValue {
    SettingValue::Text(name(s))
}

/// The sample node's generic settings (the name, radio and TX power live in the status).
fn sample_values() -> Vec<(SettingId, SettingValue)> {
    use SettingId::*;
    use SettingValue::{Action, Bits, Bool, Int};
    let mut allow = KeyList::new();
    let _ = allow.push(key8(2));
    let _ = allow.push([0xC0, 0xFF, 0xEE, 1, 2, 3, 4, 5]);
    std::vec![
        (BatteryAlert, Int(-1)),
        (AirtimeFactor, Int(1)),
        (PathHashMode, Int(1)),
        (MultiAcks, Bool(false)),
        (RxGainBoost, Bool(true)),
        (FemRxGain, Bool(false)),
        (RxDutyCycle, Bool(false)),
        (CadAuto, Bool(true)),
        (CadOffset, Int(0)),
        (CadProbeInterval, Int(0)),
        (CadBusyCap, Int(0)),
        (ClientRepeat, Bool(false)),
        (Bluetooth, Bool(true)),
        (BleName, txt("ZDeck01")),
        (ManualAdd, Bool(false)),
        (AutoAddTypes, Bits(AUTO_ADD_CHAT | AUTO_ADD_REPEATER)),
        (OverwriteOldest, Bool(true)),
        (AutoAddMaxHops, Int(0)),
        (FindAllow, SettingValue::List(allow)),
        (ContactNotices, Bool(false)),
        (FloodRetries, Int(0)),
        (FloodRetryWait, Int(0)),
        (DefaultFloodScope, txt("#hikers")),
        (DataMessages, Int(1)),
        (MeshTimeSync, Bool(true)),
        (TimeZoneName, Int(0)),
        (TimeZone, Int(0)),
        (AdvertLocation, Int(0)),
        (FixedLat, txt("-33.8547")),
        (FixedLon, txt("151.2093")),
        (SetLocationFromGps, Action),
        (TelemetryBase, Int(1)),
        (TelemetryLocation, Int(0)),
        (TelemetryEnvironment, Int(2)),
        (Gps, Bool(true)),
        (GpsInterval, Int(300)),
        (GpsFirstFix, Int(120)),
        (GpsStandby, Int(0)),
        (ScreenTimeout, Int(60)),
        (Brightness, Int(100)),
        (WakeOnMessage, Bool(true)),
        (AppVolume, Int(1)),
        (ContactOverflow, Bool(false)),
        (Restart, Action),
        (PowerOff, Action),
        (FactoryReset, Action),
    ]
}

/// The 8-byte key prefix of sample contact `seed` (1 based, as [`FakeNode::sample`] numbers
/// them).
pub fn key8(seed: u8) -> KeyPrefix {
    let p = prefix(seed);
    [
        p[0],
        p[1],
        p[2],
        p[3],
        p[4],
        p[5],
        0xC0,
        seed.wrapping_sub(1),
    ]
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
            tag: u32::from(idx) + 1,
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
            // Also an id of another chat, as in the node.
            Some(b) => all.iter().position(|m| m.id >= b).unwrap_or(all.len()),
            None => all.len(),
        };
        let start = end.saturating_sub(max);
        all[start..end].iter().for_each(|m| f(m));
        end - start
    }

    fn message(&self, id: MsgId) -> Option<Message> {
        self.msgs.iter().find(|m| m.id == id).cloned()
    }

    #[cfg(feature = "apps")]
    fn message_range(&self) -> Option<(MsgId, MsgId)> {
        Some((self.msgs.first()?.id, self.msgs.last()?.id))
    }

    #[cfg(feature = "apps")]
    fn send_target(&self, conv: ConvId) -> Option<crate::model::SendTarget> {
        self.mesh_target(conv)
    }

    #[cfg(feature = "apps")]
    fn send_bound(
        &mut self,
        to: &crate::model::SendTarget,
        body: &str,
    ) -> Result<MsgId, SendError> {
        if body.is_empty() || body.contains('\0') {
            return Err(SendError::Empty);
        }
        if matches!(to.conv, ConvId::Dm(p) if p[..] != to.bind[..6]) {
            return Err(SendError::NotFound);
        }
        // Like the node's queue: a chat that is not in the tables cannot be queued to.
        if self.mesh_target(to.conv).is_none() {
            return Err(SendError::NotFound);
        }
        if let Some(e) = self.send_error {
            return Err(e);
        }
        if body.len() > self.max_text_bytes(to.conv) {
            return Err(SendError::TooLong);
        }
        let id = self.push_out(to.conv, body, SAMPLE_NOW, Delivery::Sending, false);
        if let Some(m) = self.msgs.iter_mut().find(|m| m.id == id) {
            m.by_card_app = true;
        }
        self.bound_pending
            .push((id, to.clone(), String::from(body)));
        Ok(id)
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

    fn resend(&mut self, id: MsgId) -> Result<(), SendError> {
        if let Some(e) = self.send_error {
            return Err(e);
        }
        self.msgs
            .iter()
            .find(|m| m.id == id && m.outgoing)
            .ok_or(SendError::NotFound)?;
        self.resent.push(id);
        Ok(())
    }

    fn trace(&mut self, id: MsgId) -> Result<(), SendError> {
        if let Some(e) = self.send_error {
            return Err(e);
        }
        self.traced.push(id);
        if let Some((_, d)) = self.details.iter_mut().find(|(i, _)| *i == id) {
            d.trace = TraceView::Waiting;
        }
        self.events.push_back(NodeEvent::Detail { id });
        Ok(())
    }

    fn message_detail(&self, id: MsgId) -> Option<MsgDetail> {
        self.details
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, d)| d.clone())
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

    fn system_info(&self) -> Option<SystemInfo> {
        self.system_reads.set(self.system_reads.get() + 1);
        self.system.clone()
    }

    fn update_view(&self) -> Option<UpdateView> {
        self.update.clone()
    }

    #[cfg(feature = "apps")]
    fn card_apps(&self) -> Option<(u32, CardState)> {
        self.shelf_on.then(|| self.shelf.card_apps())
    }

    #[cfg(feature = "apps")]
    fn for_each_card_app(&self, f: &mut dyn FnMut(&CardApp)) {
        self.shelf.card_list().iter().for_each(f);
    }

    #[cfg(feature = "apps")]
    fn for_each_allowed_app(&self, f: &mut dyn FnMut(&AllowedApp)) {
        self.shelf.allowed_list().iter().for_each(f);
    }

    #[cfg(feature = "apps")]
    fn opening(&self) -> Opening {
        self.shelf.opening()
    }

    #[cfg(feature = "apps")]
    fn app_cmd(&mut self, c: AppCmd) -> Result<(), AppCmdErr> {
        if !self.shelf_on {
            return Err(AppCmdErr::Unsupported);
        }
        self.shelf.cmd(c)
    }

    #[cfg(feature = "apps")]
    fn take_app_result(&mut self) -> Option<AppResult> {
        self.shelf.results.pop_front()
    }

    fn update_cmd(&mut self, c: UpdateCmd) -> Result<(), UpdateErr> {
        if let Some(e) = self.update_error {
            return Err(e);
        }
        let Some(v) = self.update.as_mut() else {
            return Err(UpdateErr::Unavailable);
        };
        let mut next = None;
        match &c {
            UpdateCmd::Check => next = Some(UpdateState::Checking),
            UpdateCmd::Cancel | UpdateCmd::DiscardStaged => next = Some(UpdateState::Idle),
            UpdateCmd::Install | UpdateCmd::InstallAnyway | UpdateCmd::Restart => {}
            UpdateCmd::Decide {
                decision: d,
                sha256,
            } => {
                let UpdateState::AwaitDecision(img) = &v.state else {
                    return Err(UpdateErr::NotNow);
                };
                if *sha256 != img.sha256 {
                    return Err(UpdateErr::NotNow);
                }
                let want = {
                    let h = b"0123456789abcdef";
                    [
                        h[usize::from(img.sha256[0] >> 4)],
                        h[usize::from(img.sha256[0] & 15)],
                        h[usize::from(img.sha256[1] >> 4)],
                        h[usize::from(img.sha256[1] & 15)],
                    ]
                };
                match d {
                    Decision::Discard | Decision::RestartNow => next = Some(UpdateState::Idle),
                    Decision::Later => {
                        next = Some(UpdateState::Activated {
                            version: img.version.clone(),
                        })
                    }
                    Decision::InstallRestart { hex4 } | Decision::InstallLater { hex4 } => {
                        if *hex4 != want {
                            return Err(UpdateErr::WrongCode);
                        }
                        next = Some(UpdateState::Idle);
                    }
                }
            }
            UpdateCmd::WebWindow(on) => {
                if *on {
                    v.web_closed = None;
                }
                v.web = on.then(|| WebWindow {
                    left_s: 600,
                    url: Secret::from_str_lossy("http://192.168.1.50/u#K7QM-2XPA"),
                });
            }
            UpdateCmd::Hotspot(_) => return Err(UpdateErr::Unavailable),
            UpdateCmd::BleUnlock => {
                if v.ble_upload != BleUpload::Locked {
                    return Err(UpdateErr::NotNow);
                }
                v.ble_upload = BleUpload::Ready;
            }
            UpdateCmd::SaveSettings { ssid, pwd, url, .. } => {
                v.settings.ssid = ssid.clone();
                v.settings.url = url.clone();
                match pwd {
                    PwdChange::Keep => {}
                    PwdChange::Clear => v.settings.pwd_saved = false,
                    PwdChange::Set(_) => v.settings.pwd_saved = true,
                }
            }
        }
        if let Some(s) = next {
            v.state = s;
        }
        v.rev = v.rev.wrapping_add(1);
        self.update_cmds.push(c);
        Ok(())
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
            StorageCommand::DeleteBackup if self.delete_later => {}
            StorageCommand::DeleteBackup => {
                self.set_storage(|s| s.state = StorageState::Ready);
            }
            StorageCommand::DeleteOtherIds => self.set_storage(|s| s.other_ids = 0),
            StorageCommand::SetOverflow(on) => self.set_storage(|s| s.overflow = on),
            StorageCommand::ListFolder(f) => {
                match self.storage.state {
                    StorageState::Ready => {}
                    StorageState::Working { .. } => {
                        self.storage_cmds.pop();
                        return Err(StorageError::Busy);
                    }
                    _ => {
                        self.storage_cmds.pop();
                        return Err(StorageError::Unavailable);
                    }
                }
                // An accepted request replaces whatever answer was there, held or not.
                self.folder_out = None;
                self.folder_held = None;
                let result = self
                    .folders
                    .iter()
                    .find(|(id, _)| *id == f)
                    .map_or(Err(FolderError::Damaged), |(_, r)| r.clone());
                let list = FolderList { folder: f, result };
                if self.folder_hold {
                    self.folder_held = Some(list);
                } else {
                    self.folder_out = Some(list);
                    self.set_storage(|_| {});
                }
            }
        }
        Ok(())
    }

    fn take_folder(&mut self) -> Option<FolderList> {
        self.folder_out.take()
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

    fn setting(&self, id: SettingId) -> Option<SettingState> {
        if !self.generic || self.missing.contains(&id) {
            return None;
        }
        Some(SettingState {
            desc: self.desc_of(id),
            value: self.value_of(id)?,
            pending: self.pending_of(id).cloned(),
        })
    }

    /// Acts like the node: one change at a time; a refusal in the node's words; restart settings
    /// saved as pending (a radio change closes the transmit gate until the restart).
    fn setting_set(&mut self, id: SettingId, value: &SettingValue) -> Result<(), SetError> {
        let Some(st) = self.setting(id) else {
            return Err(SetError::Unavailable);
        };
        if !self.setting_results.is_empty() {
            return Err(SetError::Busy);
        }
        st.desc.check(value)?;
        let result = if let Some((rid, why)) = self.refuse.filter(|(r, _)| *r == id) {
            let _ = rid;
            Err(SetError::Refused(Reason::from_str_lossy(why)))
        } else {
            self.set_log.push((id, value.clone()));
            match (id, value) {
                (SettingId::Name, SettingValue::Text(n)) => {
                    self.settings_cmds.push(SettingsCommand::SetName(n.clone()));
                    self.status.name = n.clone();
                    self.revs.status += 1;
                    Ok(SetOutcome::Applied)
                }
                (SettingId::Bluetooth, SettingValue::Bool(on)) => {
                    // Live, as on the T-Deck: a phone is dropped when it goes off.
                    self.put(id, value.clone());
                    self.status.ble.enabled = *on;
                    self.status.ble.connected &= *on;
                    self.revs.status += 1;
                    Ok(SetOutcome::Applied)
                }
                (SettingId::AppVolume, SettingValue::Int(level)) => {
                    self.put(id, value.clone());
                    // As the T-Deck does: the new level is heard at once.
                    if *level != 0 {
                        self.samples.push(*level);
                        #[cfg(feature = "apps")]
                        if self.no_sample {
                            self.shelf.results.push_back(AppResult::NoSample);
                        }
                    }
                    Ok(SetOutcome::Applied)
                }
                (SettingId::Restart, _) => {
                    self.settings_cmds.push(SettingsCommand::Restart);
                    Ok(SetOutcome::Restarting)
                }
                (SettingId::FactoryReset, _) => Ok(SetOutcome::Restarting),
                (SettingId::PowerOff, _) => Ok(SetOutcome::PoweringOff),
                (SettingId::SetLocationFromGps, _) => {
                    let pos = self.status.gps.and_then(|g| g.position_e6);
                    match pos {
                        Some((lat, lon)) => {
                            let f = |e6: i32| SettingValue::Text(name(&crate::format::degrees(e6)));
                            self.put(SettingId::FixedLat, f(lat));
                            self.put(SettingId::FixedLon, f(lon));
                            Ok(SetOutcome::Applied)
                        }
                        None => Err(SetError::Refused(Reason::from_str_lossy(
                            "No GPS fix yet. Try outdoors.",
                        ))),
                    }
                }
                _ if st.desc.restart => {
                    match (id, value) {
                        (SettingId::Radio, SettingValue::Radio(r)) => {
                            self.settings_cmds.push(SettingsCommand::SetRadio(*r));
                            self.status.radio.state = RadioState::TxOff;
                            self.revs.status += 1;
                        }
                        (SettingId::TxPower, SettingValue::Int(d)) => {
                            self.settings_cmds
                                .push(SettingsCommand::SetTxPower(*d as i8));
                        }
                        _ => {}
                    }
                    self.pending.retain(|(i, _)| *i != id);
                    if self.value_of(id).as_ref() != Some(value) {
                        self.pending.push((id, value.clone()));
                    }
                    Ok(SetOutcome::RestartPending)
                }
                _ => {
                    self.put(id, value.clone());
                    Ok(SetOutcome::Applied)
                }
            }
        };
        self.settings_rev += 1;
        self.setting_results.push_back(SettingResult { id, result });
        Ok(())
    }

    fn setting_list_add(&mut self, id: SettingId, key: KeyPrefix) -> Result<(), SetError> {
        self.list_change(id, key, true)
    }

    fn setting_list_remove(&mut self, id: SettingId, key: KeyPrefix) -> Result<(), SetError> {
        self.list_change(id, key, false)
    }

    fn take_setting_result(&mut self) -> Option<SettingResult> {
        self.setting_results.pop_front()
    }

    fn settings_rev(&self) -> u32 {
        self.settings_rev
    }

    fn restart_pending(&self) -> bool {
        self.generic && !self.pending.is_empty()
    }

    fn display_prefs(&self) -> DisplayPrefs {
        if self.generic {
            self.display_of()
        } else {
            DisplayPrefs::default()
        }
    }

    fn preview_brightness(&mut self, pct: Option<u8>) {
        self.previews.push(pct);
    }
}

impl FakeNode {
    fn list_change(&mut self, id: SettingId, key: KeyPrefix, add: bool) -> Result<(), SetError> {
        if self.setting(id).is_none() {
            return Err(SetError::Unavailable);
        }
        if !self.setting_results.is_empty() {
            return Err(SetError::Busy);
        }
        let mut keys = match self.value_of(id) {
            Some(SettingValue::List(k)) => k,
            _ => KeyList::new(),
        };
        let result = if add {
            if keys.contains(&key) {
                Ok(SetOutcome::Applied)
            } else if keys.push(key).is_err() {
                Err(SetError::Refused(Reason::from_str_lossy("List full (8)")))
            } else {
                Ok(SetOutcome::Applied)
            }
        } else {
            keys.retain(|k| *k != key);
            Ok(SetOutcome::Applied)
        };
        if result.is_ok() {
            self.list_log.push((add, key));
            self.put(id, SettingValue::List(keys));
        }
        self.setting_results.push_back(SettingResult { id, result });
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
    let mut ui = booted(&mut ne);
    key(&mut ui, &mut ne, b'a', t);
    out.push(("apps-none", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'a', t);
    key(&mut ui, &mut n, 13, t);
    out.push(("apps-sysinfo", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'a', t);
    key(&mut ui, &mut n, 13, t);
    key(&mut ui, &mut n, b' ', t);
    out.push(("apps-sysinfo-page2", ui));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'a', t);
    key(&mut ui, &mut n, 13, t);
    for _ in 0..30 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("apps-sysinfo-end", ui));
    // A tight device: both heaps nearly full, the stack nearly used up, a nearly full card.
    let mut tight = FakeNode::sample();
    tight.system = Some(SystemInfo {
        heap_internal: Some(HeapUse {
            size: 147_456,
            used: 135_168,
        }),
        heap_psram: Some(HeapUse {
            size: 8 << 20,
            used: 8_200_000,
        }),
        stack: Some(StackUse {
            size: 148_000,
            min_free: 2_048,
        }),
        reset_reason: text("Panic: stack overflow in task main"),
        ..sample_system()
    });
    tight.set_storage(|s| {
        s.state = StorageState::Ready;
        s.total_mb = 30_436;
        s.free_mb = 1_200;
        s.warn = true;
    });
    let mut ui = booted(&mut tight);
    key(&mut ui, &mut tight, b'a', t);
    key(&mut ui, &mut tight, 13, t);
    key(&mut ui, &mut tight, b' ', t);
    out.push(("apps-sysinfo-tight", ui));
    // A board with no PSRAM and nothing it can say about its image or its stack.
    let mut bare = FakeNode::sample();
    bare.system = Some(SystemInfo {
        heap_internal: Some(HeapUse {
            size: 80_000,
            used: 20_000,
        }),
        ..SystemInfo::default()
    });
    let mut ui = booted(&mut bare);
    key(&mut ui, &mut bare, b'a', t);
    key(&mut ui, &mut bare, 13, t);
    out.push(("apps-sysinfo-bare", ui));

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

    // Settings: the menu, then each page, editor and sheet.
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'e', t);
    out.push(("settings", ui));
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
    // Messages typed in the phone app: delivered, sent, and failed (with the long name column
    // and the flood note), in a DM and in a channel.
    let mut na = FakeNode::sample();
    na.push_out_via_app(
        ConvId::Dm(prefix(2)),
        "Sent from the phone, on my way",
        SAMPLE_NOW - 120,
        Delivery::Acked,
        false,
    );
    na.push_out_via_app(
        ConvId::Dm(prefix(2)),
        "Second one, still waiting for the ACK",
        SAMPLE_NOW - 60,
        Delivery::Sent,
        true,
    );
    na.push_out_via_app(
        ConvId::Dm(prefix(2)),
        "And one that never got through",
        SAMPLE_NOW - 30,
        Delivery::Failed,
        false,
    );
    na.push_out_via_app(
        ConvId::Channel(0),
        "Channel message from the phone",
        SAMPLE_NOW - 20,
        Delivery::Sent,
        false,
    );
    let mut ui = booted(&mut na);
    key(&mut ui, &mut na, b'c', t);
    key(&mut ui, &mut na, 13, t);
    out.push(("chat-dm-via-phone", ui));
    let mut ui = booted(&mut na);
    key(&mut ui, &mut na, b'c', t);
    key(&mut ui, &mut na, 13, t);
    key(&mut ui, &mut na, 13, t); // Details sheet on the newest message
    out.push(("chat-via-phone-details-sheet", ui));
    let mut ui = booted(&mut na);
    key(&mut ui, &mut na, b'c', t);
    ball(&mut ui, &mut na, 0, 1, t);
    key(&mut ui, &mut na, 13, t);
    out.push(("chat-channel-via-phone", ui));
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

    // The battery field at 100 % (charging), at a low value, on USB (external power, no charge
    // shown) and settling after USB went away.
    for (name, mv, percent, charging, source) in [
        (
            "home-battery-full",
            4_180,
            100,
            Some(true),
            BatterySource::Cell,
        ),
        (
            "home-battery-low",
            3_420,
            7,
            Some(false),
            BatterySource::Cell,
        ),
        (
            "home-battery-usb",
            4_480,
            100,
            None,
            BatterySource::External,
        ),
        (
            "home-battery-settling",
            4_110,
            92,
            None,
            BatterySource::Settling,
        ),
    ] {
        let mut nb = FakeNode::sample();
        nb.status.battery = Some(Battery {
            mv,
            percent,
            charging,
            source,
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
    shade_scenarios(&mut out);
    msg_detail_scenarios(&mut out);
    crate::sim_fw::scenarios(&mut out);
    out
}

/// A hop of a path for a [`MsgDetail`]: a one-byte hash, the contact it resolves to, whether
/// several contacts match it, and its trace SNR.
pub fn sim_hop(hash: u8, who: Option<&str>, ambiguous: bool, snr_x4: Option<i8>) -> Hop {
    Hop {
        hash: [hash, 0, 0],
        size: 1,
        name: who.map(name),
        ambiguous,
        snr_x4,
    }
}

/// An empty [`MsgDetail`] of a received message.
pub fn sim_detail() -> MsgDetail {
    MsgDetail {
        hops: heapless::Vec::new(),
        hop_count: 0,
        rssi_dbm: None,
        repeats: heapless::Vec::new(),
        repeats_more: false,
        repeats_tracked: false,
        can_resend: false,
        trace: TraceView::Idle,
    }
}

/// Opens the newest chat and the sheet of its newest message, then runs `keys` (13 is Enter,
/// 1 and 2 the trackball down and up).
pub fn msg_sheet(n: &mut FakeNode, conv: ConvId, keys: &[u8]) -> Ui {
    let t = 2000;
    let mut ui = booted(n);
    key(&mut ui, n, b'c', t);
    for _ in 0..n.convs.iter().position(|c| c.id == conv).unwrap_or(0) {
        ball(&mut ui, n, 0, 1, t);
    }
    key(&mut ui, n, 13, t);
    key(&mut ui, n, 13, t);
    for &k in keys {
        match k {
            1 => ball(&mut ui, n, 0, 1, t),
            _ => key(&mut ui, n, k, t),
        }
    }
    ui
}

fn msg_detail_scenarios(out: &mut Vec<(&'static str, Ui)>) {
    let dm = ConvId::Dm(prefix(2));
    let chan = ConvId::Channel(0);
    let new = SAMPLE_NOW - 5;

    // A DM received over three repeaters: one known, one ambiguous, one unknown.
    let mut n = FakeNode::sample();
    let id = n.push_in(
        dm,
        "Am\u{e9}lie",
        "Almost there, ten minutes",
        new,
        Route::Flood { hops: 3 },
        Some(22),
    );
    let mut d = sim_detail();
    d.hop_count = 3;
    d.rssi_dbm = Some(-97);
    for h in [
        sim_hop(0xB3, Some("Hopper-rpt"), false, None),
        sim_hop(0x4F, None, true, None),
        sim_hop(0x9A, None, false, None),
    ] {
        let _ = d.hops.push(h);
    }
    n.details.push((id, d.clone()));
    n.refresh_for_test();
    out.push(("msgdetail-received", msg_sheet(&mut n, dm, &[])));
    out.push(("msgdetail-path", msg_sheet(&mut n, dm, &[13])));
    out.push(("msgdetail-trace-ask", msg_sheet(&mut n, dm, &[13, 13])));
    // Cancel is highlighted: a stray Enter goes back to the path page.
    let mut ui = msg_sheet(&mut n, dm, &[13, 13]);
    out.push(("msgdetail-trace-ask-cancelled", {
        key(&mut ui, &mut n, 13, 2000);
        ui
    }));
    let mut ui = msg_sheet(&mut n, dm, &[13, 13]);
    ball(&mut ui, &mut n, 0, -1, 2000);
    key(&mut ui, &mut n, 13, 2000);
    out.push(("msgdetail-trace-waiting", ui));
    let mut ui = msg_sheet(&mut n, dm, &[13, 13]);
    ball(&mut ui, &mut n, 0, -1, 2000);
    key(&mut ui, &mut n, 13, 2000);
    if let Some((_, dd)) = n.details.iter_mut().find(|(i, _)| *i == id) {
        let mut hops = heapless::Vec::new();
        for h in [
            sim_hop(0xB3, Some("Hopper-rpt"), false, Some(26)),
            sim_hop(0x4F, None, true, Some(18)),
            sim_hop(0x9A, None, false, Some(-6)),
            sim_hop(0x4F, None, true, Some(20)),
            sim_hop(0xB3, Some("Hopper-rpt"), false, Some(24)),
            sim_hop(0x01, Some("me"), false, Some(28)),
        ] {
            let _ = hops.push(h);
        }
        dd.trace = TraceView::Done {
            hops: alloc::boxed::Box::new(hops),
            end_snr_x4: 28,
        };
    }
    n.events.push_back(NodeEvent::Detail { id });
    ui.sync(&mut n, 2100);
    out.push(("msgdetail-trace-done", ui));

    // A channel message that came direct, and one over many hops with long names.
    let mut n = FakeNode::sample();
    let id = n.push_in(
        chan,
        "Ola",
        "Anyone at the summit?",
        new,
        Route::Direct,
        Some(30),
    );
    let mut d = sim_detail();
    d.rssi_dbm = Some(-71);
    n.details.push((id, d));
    n.refresh_for_test();
    out.push((
        "msgdetail-channel-direct-path",
        msg_sheet(&mut n, chan, &[13]),
    ));
    let mut n = FakeNode::sample();
    let id = n.push_in(
        chan,
        "Ola",
        "Relayed a long way",
        new,
        Route::Flood { hops: 14 },
        Some(-12),
    );
    let mut d = sim_detail();
    d.hop_count = 14;
    for i in 0..14u8 {
        let who = (i % 3 == 0).then_some("Northridge Mountain-Top Relay 07");
        let _ = d.hops.push(sim_hop(0x20 + i, who, i % 5 == 1, None));
    }
    n.details.push((id, d));
    n.refresh_for_test();
    out.push(("msgdetail-path-long", msg_sheet(&mut n, chan, &[13])));

    // A channel message we sent: three repeaters heard.
    let mut n = FakeNode::sample();
    let id = n.push_out(
        chan,
        "Meet at the trailhead at nine",
        new,
        Delivery::Repeated,
        false,
    );
    let mut d = sim_detail();
    d.repeats_tracked = true;
    d.can_resend = true;
    for h in [
        sim_hop(0xB3, Some("Hopper-rpt"), false, None),
        sim_hop(0x4F, None, true, None),
        sim_hop(0x9A, None, false, None),
    ] {
        let _ = d.repeats.push(h);
    }
    n.details.push((id, d));
    n.refresh_for_test();
    out.push(("msgdetail-sent", msg_sheet(&mut n, chan, &[])));
    out.push((
        "msgdetail-sent-repeats",
        msg_sheet(&mut n, chan, &[1, 1, 13]),
    ));
    out.push(("msgdetail-sent-resend-ask", msg_sheet(&mut n, chan, &[13])));
    out.push(("msgdetail-sent-new-ask", msg_sheet(&mut n, chan, &[1, 13])));
    // One that was written to the channel that had the slot before.
    if let Some(m) = n.msgs.iter_mut().find(|m| m.id == id) {
        m.other_channel = true;
    }
    n.refresh_for_test();
    out.push((
        "msgdetail-other-channel-ask",
        msg_sheet(&mut n, chan, &[1, 13]),
    ));

    // Sent a moment ago, nobody heard it yet; a failed DM; an app DM acked along a path.
    let mut n = FakeNode::sample();
    let id = n.push_out_via_app(chan, "Test from the phone", new, Delivery::Sent, false);
    let mut d = sim_detail();
    d.repeats_tracked = true;
    d.can_resend = true;
    n.details.push((id, d));
    n.refresh_for_test();
    out.push((
        "msgdetail-sent-none-heard-phone",
        msg_sheet(&mut n, chan, &[]),
    ));
    out.push((
        "msgdetail-sent-none-heard-page",
        msg_sheet(&mut n, chan, &[1, 1, 13]),
    ));
    let mut n = FakeNode::sample();
    n.push_out(dm, "Are you there?", new, Delivery::Failed, true);
    out.push(("msgdetail-sent-failed-dm", msg_sheet(&mut n, dm, &[])));
    let mut n = FakeNode::sample();
    n.push_out(dm, "On my way", new, Delivery::Acked, false);
    out.push(("msgdetail-sent-dm-acked", msg_sheet(&mut n, dm, &[])));
}

/// A GPS with a fix (at the NMEA 0183 example position, not anyone's real place).
pub const SAMPLE_GPS_FIX: GpsStatus = GpsStatus {
    found: true,
    on: true,
    fix: true,
    sats: 9,
    position_e6: Some((48_117_300, 11_516_667)),
    alt_m: Some(545),
    pos_at_ms: Some(0),
};

/// A synced UI on the Settings page `page` of `n` (Advanced through the Radio page's link).
pub fn open_page(n: &mut FakeNode, page: Page, now: u32) -> Ui {
    let mut ui = booted(n);
    key(&mut ui, n, b'e', now);
    let target = if page == Page::RadioAdvanced {
        Page::Radio
    } else {
        page
    };
    for _ in 0..16 {
        if ui.menu.get(ui.settings_sel) == Some(&Entry::Page(target)) {
            break;
        }
        ball(&mut ui, n, 0, 1, now);
    }
    key(&mut ui, n, 13, now);
    if page == Page::RadioAdvanced {
        assert!(focus_row(&mut ui, n, Kind::Link(Page::RadioAdvanced), now));
        key(&mut ui, n, 13, now);
    }
    ui
}

/// Moves the focus of the open page to the row of `kind`; false when there is none.
pub fn focus_row(ui: &mut Ui, n: &mut FakeNode, kind: Kind, now: u32) -> bool {
    for dy in [1i8, -1] {
        for _ in 0..40 {
            if ui.info_rows.get(ui.info_sel).map(|r| r.kind) == Some(kind) {
                return true;
            }
            let before = ui.info_sel;
            ball(ui, n, 0, dy, now);
            if ui.info_sel == before {
                break;
            }
        }
    }
    false
}

/// A UI with the editor of `id` open (from its page).
pub fn open_setting(n: &mut FakeNode, page: Page, id: SettingId, now: u32) -> Ui {
    let mut ui = open_page(n, page, now);
    assert!(
        focus_row(&mut ui, n, Kind::Setting(id), now),
        "{id:?} on {page:?}"
    );
    key(&mut ui, n, 13, now);
    ui
}

/// The settings pages, editors, sheets and states.
fn settings_scenarios(out: &mut Vec<(&'static str, Ui)>) {
    let t = 2000;
    // The menu scrolled to its end, and with saved changes waiting for a restart.
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'e', t);
    for _ in 0..12 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("settings-menu-scrolled", ui));
    let mut n = FakeNode::sample();
    n.pending.push((SettingId::TxPower, SettingValue::Int(17)));
    n.pending
        .push((SettingId::Bluetooth, SettingValue::Bool(false)));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'e', t);
    out.push(("settings-menu-restart-pending", ui));

    // Every page.
    for (name, page) in [
        ("settings-device", Page::Device),
        ("settings-radio", Page::Radio),
        ("settings-radio-advanced", Page::RadioAdvanced),
        ("settings-bluetooth", Page::Bluetooth),
        ("settings-mesh", Page::Mesh),
        ("settings-display", Page::Display),
        ("settings-sound", Page::Sound),
        ("settings-keys", Page::Keys),
        ("settings-danger", Page::Danger),
    ] {
        let mut n = FakeNode::sample();
        out.push((name, open_page(&mut n, page, t)));
    }
    // The volume: its picker, the page while there is no output, and Off that the flash did not take.
    let mut n = FakeNode::sample();
    out.push((
        "settings-sound-picker",
        open_setting(&mut n, Page::Sound, SettingId::AppVolume, t),
    ));
    let mut n = FakeNode::sample();
    n.off_now
        .push((SettingId::AppVolume, "Sound is not available now."));
    out.push(("settings-sound-not-now", open_page(&mut n, Page::Sound, t)));
    let mut n = FakeNode::sample();
    n.refuse = Some((SettingId::AppVolume, crate::setting::VOLUME_HELD));
    let mut ui = open_setting(&mut n, Page::Sound, SettingId::AppVolume, t);
    ball(&mut ui, &mut n, 0, -1, t);
    key(&mut ui, &mut n, 13, t);
    n.put(SettingId::AppVolume, SettingValue::Int(0));
    ui.sync(&mut n, t + 10);
    out.push(("settings-sound-not-saved", ui));
    // The Mesh page further down, the retry wait greyed while flood retries are Off.
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Mesh, t);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::FloodRetryWait), t);
    out.push(("settings-mesh-retry-wait-greyed", ui));
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Mesh, t);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::TimeZone), t);
    out.push(("settings-mesh-scrolled", ui));
    // The advanced page at its end (client repeat).
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::RadioAdvanced, t);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::ClientRepeat), t);
    out.push(("settings-radio-advanced-scrolled", ui));
    // Location: no GPS (sharing and telemetry only), a GPS with a fix, Fixed with its fields.
    let mut n = FakeNode::sample();
    out.push((
        "settings-location-no-gps",
        open_page(&mut n, Page::Location, t),
    ));
    let mut n = FakeNode::sample();
    n.status.gps = Some(SAMPLE_GPS_FIX);
    let mut ui = open_page(&mut n, Page::Location, t);
    out.push(("settings-location", {
        let mut u = open_page(&mut n, Page::Location, t);
        focus_row(&mut u, &mut n, Kind::Setting(SettingId::GpsStandby), t);
        u
    }));
    focus_row(
        &mut ui,
        &mut n,
        Kind::Setting(SettingId::SetLocationFromGps),
        t,
    );
    out.push(("settings-location-gps-fix", ui));
    let mut n = FakeNode::sample();
    n.status.gps = Some(GpsStatus {
        fix: false,
        sats: 2,
        ..SAMPLE_GPS_FIX
    });
    n.put(SettingId::AdvertLocation, SettingValue::Int(2));
    let mut ui = open_page(&mut n, Page::Location, t);
    focus_row(
        &mut ui,
        &mut n,
        Kind::Setting(SettingId::SetLocationFromGps),
        t,
    );
    out.push(("settings-location-fixed-no-fix", ui));
    let mut n = FakeNode::sample();
    n.status.gps = Some(GpsStatus {
        on: false,
        ..SAMPLE_GPS_FIX
    });
    n.put(SettingId::Gps, SettingValue::Bool(false));
    let mut ui = open_page(&mut n, Page::Location, t);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::GpsInterval), t);
    out.push(("settings-location-gps-off", ui));

    // The PIN shown for ten seconds.
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Bluetooth, t);
    focus_row(&mut ui, &mut n, Kind::ShowPin, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-bluetooth-pin-revealed", ui));
    // The GPS rows of the Device page: a fix, searching after a fix, off, and no module.
    for (name, gps) in [
        ("settings-device-gps-fix", SAMPLE_GPS_FIX),
        (
            "settings-device-gps-searching",
            GpsStatus {
                found: true,
                on: true,
                fix: false,
                sats: 3,
                position_e6: Some((-33_854_667, 151_209_300)),
                alt_m: Some(12),
                pos_at_ms: Some(0),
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
        out.push((name, open_page(&mut ng, Page::Device, t)));
    }

    // The name editor, its sheet, a refusal, a name with untypeable characters.
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Device, SettingId::Name, t);
    for _ in 0..7 {
        key(&mut ui, &mut n, 8, t);
    }
    type_str(&mut ui, &mut n, "Trail Deck", t);
    out.push(("settings-name-editor", ui));
    let mut ui = open_setting(&mut n, Page::Device, SettingId::Name, t);
    type_str(&mut ui, &mut n, "-2", t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-name-confirm", ui));
    let mut ui = open_setting(&mut n, Page::Device, SettingId::Name, t);
    type_str(&mut ui, &mut n, ":x", t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-name-refused", ui));
    let mut n2 = FakeNode::sample();
    n2.status.name = Name::new();
    let _ = n2.status.name.push_str("Zo\u{eb} Deck");
    out.push((
        "settings-name-untypeable",
        open_setting(&mut n2, Page::Device, SettingId::Name, t),
    ));
    // The preset list, its sheet (Cancel, the default), the restart question once the node
    // saved it for the next boot, and the Radio page after "Later" (pending tags).
    for (name, stage) in [
        ("settings-preset-list", 1),
        ("settings-preset-confirm", 2),
        ("settings-restart-sheet", 3),
        ("settings-radio-restart-pending", 4),
    ] {
        let mut n = FakeNode::sample();
        let mut ui = open_page(&mut n, Page::Radio, t);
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
            ui.sync(&mut n, t + 30);
        }
        out.push((name, ui));
    }
    // The TX power stepper and its sheet.
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Radio, SettingId::TxPower, t);
    for _ in 0..5 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("settings-tx-editor", ui));
    let mut ui = open_setting(&mut n, Page::Radio, SettingId::TxPower, t);
    for _ in 0..5 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-tx-confirm", ui));
    // A node that does not allow editing keeps the read-only pages.
    let mut n = FakeNode::sample();
    n.generic = false;
    n.limits = None;
    out.push((
        "settings-radio-read-only",
        open_page(&mut n, Page::Radio, t),
    ));

    // The numeric stepper: coarse buttons, typing, out of range, specials, log steps, preview.
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Display, SettingId::ScreenTimeout, t);
    ball(&mut ui, &mut n, 0, -1, t);
    out.push(("settings-number-coarse", ui));
    let mut ui = open_setting(&mut n, Page::Display, SettingId::ScreenTimeout, t);
    type_str(&mut ui, &mut n, "12", t);
    out.push(("settings-number-typing", ui));
    let mut ui = open_setting(&mut n, Page::Display, SettingId::ScreenTimeout, t);
    type_str(&mut ui, &mut n, "400", t);
    out.push(("settings-number-out-of-range", ui));
    let ui = open_setting(&mut n, Page::Mesh, SettingId::FloodRetries, t);
    out.push(("settings-number-special", ui));
    let mut n = FakeNode::sample();
    n.put(SettingId::FloodRetries, SettingValue::Int(2));
    out.push((
        "settings-number-retry-wait-auto",
        open_setting(&mut n, Page::Mesh, SettingId::FloodRetryWait, t),
    ));
    let mut n = FakeNode::sample();
    out.push((
        "settings-number-battery-two-specials",
        open_setting(&mut n, Page::Device, SettingId::BatteryAlert, t),
    ));
    let mut n = FakeNode::sample();
    n.status.gps = Some(SAMPLE_GPS_FIX);
    let mut ui = open_setting(&mut n, Page::Location, SettingId::GpsInterval, t);
    ball(&mut ui, &mut n, 0, -1, t);
    out.push(("settings-number-log-steps", ui));
    let mut n = FakeNode::sample();
    out.push((
        "settings-number-time-zone",
        open_setting(&mut n, Page::Mesh, SettingId::TimeZone, t),
    ));
    let mut ui = open_setting(&mut n, Page::Display, SettingId::Brightness, t);
    for _ in 0..4 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("settings-brightness-preview", ui));

    // Pickers: an enum, the multi-select (and with nothing ticked).
    let mut n = FakeNode::sample();
    out.push((
        "settings-enum-picker",
        open_setting(&mut n, Page::Mesh, SettingId::DataMessages, t),
    ));
    // The time zone: the picker at the current zone, at its first and last choice, the Mesh
    // page with a named zone (the manual offset greyed), and the screens in other zones.
    for (name, zone) in [
        ("settings-time-zone-picker", 6),
        ("settings-time-zone-picker-top", 0),
        ("settings-time-zone-picker-end", 49),
    ] {
        let mut n = FakeNode::sample();
        n.put(SettingId::TimeZoneName, SettingValue::Int(zone));
        out.push((
            name,
            open_setting(&mut n, Page::Mesh, SettingId::TimeZoneName, t),
        ));
    }
    let mut n = FakeNode::sample();
    n.put(SettingId::TimeZoneName, SettingValue::Int(6));
    let mut ui = open_page(&mut n, Page::Mesh, t);
    assert!(focus_row(
        &mut ui,
        &mut n,
        Kind::Setting(SettingId::TimeZoneName),
        t
    ));
    out.push(("settings-mesh-time-zone-named", ui));
    let mut n = FakeNode::sample();
    n.put(SettingId::TimeZoneName, SettingValue::Int(35));
    out.push(("home-time-zone-kolkata", booted(&mut n)));
    let mut n = multi_day_node();
    n.put(SettingId::TimeZoneName, SettingValue::Int(49));
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, t);
    out.push(("chat-day-dividers-time-zone-kiritimati", ui));
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::AutoAddTypes, t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-bits-editor", ui));
    let mut n = FakeNode::sample();
    n.put(SettingId::AutoAddTypes, SettingValue::Bits(0));
    out.push((
        "settings-bits-none",
        open_setting(&mut n, Page::Mesh, SettingId::AutoAddTypes, t),
    ));

    // The list editor, an entry marked removed, its picker, the touch mini-sheet, a full list.
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::FindAllow, t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 8, t);
    out.push(("settings-list-editor", ui));
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::FindAllow, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-list-picker", ui));
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::FindAllow, t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "ho", t);
    out.push(("settings-list-picker-filtered", ui));
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::FindAllow, t);
    tap(
        &mut ui,
        &mut n,
        100,
        crate::theme::CONTENT.y + 28 + 14,
        3000,
    );
    out.push(("settings-list-mini-sheet", ui));
    let mut n = FakeNode::sample();
    let mut full = KeyList::new();
    for i in 1..=8u8 {
        let _ = full.push(key8(i));
    }
    n.put(SettingId::FindAllow, SettingValue::List(full));
    out.push((
        "settings-list-full",
        open_setting(&mut n, Page::Mesh, SettingId::FindAllow, t),
    ));

    // The PIN editor: masked, shown, mismatched, its sheet.
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Bluetooth, SettingId::BlePin, t);
    type_str(&mut ui, &mut n, "654321", t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "65", t);
    out.push(("settings-pin-editor", ui));
    let mut ui = open_setting(&mut n, Page::Bluetooth, SettingId::BlePin, t);
    type_str(&mut ui, &mut n, "654321", t);
    key(&mut ui, &mut n, 9, t);
    out.push(("settings-pin-shown", ui));
    let mut ui = open_setting(&mut n, Page::Bluetooth, SettingId::BlePin, t);
    type_str(&mut ui, &mut n, "654321", t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "654322", t);
    out.push(("settings-pin-mismatch", ui));
    let mut ui = open_setting(&mut n, Page::Bluetooth, SettingId::BlePin, t);
    type_str(&mut ui, &mut n, "012345", t);
    out.push(("settings-pin-leading-zero", ui));
    let mut ui = open_setting(&mut n, Page::Bluetooth, SettingId::BlePin, t);
    type_str(&mut ui, &mut n, "654321", t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "654321", t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-pin-confirm", ui));
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Bluetooth, SettingId::BleName, t);
    type_str(&mut ui, &mut n, "-ble", t);
    out.push(("settings-ble-name-editor", ui));

    // The custom radio editor: as opened, edited, an invalid frequency, a refusal, its sheet.
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Radio, t);
    focus_row(&mut ui, &mut n, Kind::CustomRadio, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-custom-radio", ui));
    let custom = |n: &mut FakeNode| {
        let mut ui = open_page(n, Page::Radio, t);
        focus_row(&mut ui, n, Kind::CustomRadio, t);
        key(&mut ui, n, 13, t);
        type_str(&mut ui, n, "906.875", t);
        ball(&mut ui, n, 0, 1, t);
        key(&mut ui, n, b'+', t);
        key(&mut ui, n, b'+', t);
        ball(&mut ui, n, 0, 1, t);
        key(&mut ui, n, b'+', t);
        key(&mut ui, n, b'+', t);
        ui
    };
    out.push(("settings-custom-radio-edited", custom(&mut n)));
    let mut ui = open_page(&mut n, Page::Radio, t);
    focus_row(&mut ui, &mut n, Kind::CustomRadio, t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "3000", t);
    out.push(("settings-custom-radio-invalid", ui));
    let mut ui = custom(&mut n);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-custom-radio-confirm", ui));
    let mut n = FakeNode::sample();
    n.refuse = Some((SettingId::Radio, "Error: unsupported radio params"));
    let mut ui = custom(&mut n);
    key(&mut ui, &mut n, 13, t);
    ball(&mut ui, &mut n, 0, -1, t);
    key(&mut ui, &mut n, 13, t);
    ui.sync(&mut n, t + 10);
    out.push(("settings-custom-radio-refused", ui));

    // Toggles: saved (the hint bar says so), refused in the node's words, a confirm toggle.
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::RadioAdvanced, t);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::MultiAcks), t);
    key(&mut ui, &mut n, 13, t);
    ui.sync(&mut n, t + 10);
    out.push(("settings-toggle-saved", ui));
    let mut n = FakeNode::sample();
    n.refuse = Some((SettingId::MultiAcks, "Error: not now"));
    let mut ui = open_page(&mut n, Page::RadioAdvanced, t);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::MultiAcks), t);
    key(&mut ui, &mut n, 13, t);
    ui.sync(&mut n, t + 10);
    out.push(("settings-toggle-refused", ui));
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Bluetooth, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-ble-off-confirm", ui));
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::RadioAdvanced, t);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::ClientRepeat), t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-repeat-confirm", ui));
    // The fixed latitude editor (a decimal field).
    let mut n = FakeNode::sample();
    n.put(SettingId::AdvertLocation, SettingValue::Int(2));
    let mut ui = open_setting(&mut n, Page::Location, SettingId::FixedLat, t);
    key(&mut ui, &mut n, 8, t);
    key(&mut ui, &mut n, 8, t);
    out.push(("settings-decimal-editor", ui));
    let mut n = FakeNode::sample();
    n.status.gps = Some(SAMPLE_GPS_FIX);
    let mut ui = open_page(&mut n, Page::Location, t);
    focus_row(
        &mut ui,
        &mut n,
        Kind::Setting(SettingId::SetLocationFromGps),
        t,
    );
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-set-location-confirm", ui));

    // The Danger zone: restart, power off, and the factory reset's two steps.
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Danger, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-danger-restart", ui));
    let mut ui = open_page(&mut n, Page::Danger, t);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::PowerOff), t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-danger-power-off", ui));
    let reset = |n: &mut FakeNode| {
        let mut ui = open_page(n, Page::Danger, t);
        focus_row(&mut ui, n, Kind::Setting(SettingId::FactoryReset), t);
        key(&mut ui, n, 13, t);
        ui
    };
    out.push(("settings-reset-sheet", reset(&mut n)));
    let mut ui = reset(&mut n);
    ball(&mut ui, &mut n, 0, -1, t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "zdeck", t);
    out.push(("settings-reset-typing", ui));
    let mut ui = reset(&mut n);
    ball(&mut ui, &mut n, 0, -1, t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "ZDeck01", t);
    out.push(("settings-reset-match", ui));
    let mut ui = reset(&mut n);
    ball(&mut ui, &mut n, 0, -1, t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "ZDeck01", t);
    key(&mut ui, &mut n, 13, t);
    out.push(("settings-reset-erasing", ui));
    let mut n2 = FakeNode::sample();
    n2.status.name = Name::new();
    let _ = n2.status.name.push_str("Zo\u{eb} Deck");
    let mut ui = reset(&mut n2);
    ball(&mut ui, &mut n2, 0, -1, t);
    key(&mut ui, &mut n2, 13, t);
    type_str(&mut ui, &mut n2, "ERA", t);
    out.push(("settings-reset-erase-fallback", ui));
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

/// A folder row.
pub fn folder_row(name: &str, id: u32, hidden: bool) -> FileRow {
    FileRow {
        name: heapless::String::try_from(name).expect("a name of 12 bytes"),
        kind: FileKind::Folder(FolderId(Some(id))),
        hidden,
    }
}

/// A file row.
pub fn file_row(name: &str, bytes: u32, hidden: bool) -> FileRow {
    FileRow {
        name: heapless::String::try_from(name).expect("a name of 12 bytes"),
        kind: FileKind::File { bytes },
        hidden,
    }
}

/// The folder ids of [`sample_folders`].
pub mod sample_ids {
    /// `APPS`.
    pub const APPS: u32 = 10;
    /// `APPS/NOTES`.
    pub const NOTES: u32 = 11;
    /// `EMPTY`.
    pub const EMPTY: u32 = 12;
    /// `MANY`, with more than 200 entries.
    pub const MANY: u32 = 13;
    /// `BAD`, which is damaged.
    pub const BAD: u32 = 14;
    /// `EMBER`.
    pub const EMBER: u32 = 15;
    /// `SYSTEM~1`, hidden.
    pub const SYSTEM: u32 = 16;
}

/// A card with a root of folders and files, one folder inside another, an empty folder, one with
/// more than 200 entries, a damaged one and hidden entries.
pub fn sample_folders() -> Vec<(FolderId, Result<FolderRows, FolderError>)> {
    use alloc::{format, vec};
    use sample_ids::*;
    let rows = |rows: Vec<FileRow>, more: bool| Ok(FolderRows { rows, more });
    let many: Vec<FileRow> = (0..200)
        .map(|i| file_row(&format!("F{i:04}.TXT"), 100 + i * 37, false))
        .collect();
    vec![
        (
            FolderId(None),
            rows(
                vec![
                    folder_row("APPS", APPS, false),
                    folder_row("BAD", BAD, false),
                    folder_row("EMBER", EMBER, false),
                    folder_row("EMPTY", EMPTY, false),
                    folder_row("MANY", MANY, false),
                    folder_row("SYSTEM~1", SYSTEM, true),
                    file_row("BIG.BIN", 3_600_000, false),
                    file_row("DESKTOP.INI", 62, true),
                    file_row("NOTES.TXT", 1_234, false),
                    file_row("README.MD", 512, false),
                ],
                false,
            ),
        ),
        (
            FolderId(Some(APPS)),
            rows(vec![folder_row("NOTES", NOTES, false)], false),
        ),
        (
            FolderId(Some(NOTES)),
            rows(
                vec![
                    file_row("ICON.BMP", 2_048, false),
                    file_row("INFO.TXT", 120, false),
                    file_row("MAIN.LUA", 4_300, false),
                ],
                false,
            ),
        ),
        (
            FolderId(Some(EMBER)),
            rows(vec![file_row("INDEX.DAT", 65_536, false)], false),
        ),
        (FolderId(Some(EMPTY)), rows(Vec::new(), false)),
        (FolderId(Some(MANY)), rows(many, true)),
        (FolderId(Some(BAD)), Err(FolderError::Damaged)),
        (FolderId(Some(SYSTEM)), rows(Vec::new(), false)),
    ]
}

/// A Storage screen on a ready card with [`sample_folders`], the Files page open at the root and
/// its list taken.
pub fn files_page() -> (FakeNode, Ui) {
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |_| {});
    n.folders = sample_folders();
    // "Browse files" is the second row.
    ball(&mut ui, &mut n, 0, 1, 2200);
    key(&mut ui, &mut n, 13, 2300);
    ui.sync(&mut n, 2310);
    (n, ui)
}

/// Opens the folder at entry `i` of the page (down `i` times, then Enter) and takes its list.
pub fn files_enter(ui: &mut Ui, n: &mut FakeNode, i: usize, now: u32) {
    for k in 0..i {
        ball(ui, n, 0, 1, now + k as u32);
    }
    key(ui, n, 13, now + 50);
    ui.sync(n, now + 60);
}

fn files_scenarios(out: &mut Vec<(&'static str, Ui)>) {
    // The root: folders first, then files, hidden ones dimmed.
    out.push(("files-root", files_page().1));
    // A hidden entry focused.
    let (mut n, mut ui) = files_page();
    for _ in 0..5 {
        ball(&mut ui, &mut n, 0, 1, 2400);
    }
    out.push(("files-hidden", ui));
    // A sub-folder two levels down.
    let (mut n, mut ui) = files_page();
    files_enter(&mut ui, &mut n, 0, 2400);
    files_enter(&mut ui, &mut n, 0, 2500);
    out.push(("files-subfolder", ui));
    // Empty.
    let (mut n, mut ui) = files_page();
    files_enter(&mut ui, &mut n, 3, 2400);
    out.push(("files-empty", ui));
    // More than 200: at the end of the list, where the note is.
    let (mut n, mut ui) = files_page();
    files_enter(&mut ui, &mut n, 4, 2400);
    for _ in 0..205 {
        ball(&mut ui, &mut n, 0, 1, 2600);
    }
    out.push(("files-many", ui));
    // Damaged.
    let (mut n, mut ui) = files_page();
    files_enter(&mut ui, &mut n, 1, 2400);
    out.push(("files-damaged", ui));
    // Waiting for the node.
    let (mut n, mut ui) = files_page();
    n.folder_hold = true;
    files_enter(&mut ui, &mut n, 0, 2400);
    out.push(("files-reading", ui));
}

fn storage_scenarios(out: &mut Vec<(&'static str, Ui)>) {
    files_scenarios(out);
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
    let screens: [(&'static str, StorageState); 10] = [
        ("storage-no-card", StorageState::NoCard),
        ("storage-starting", StorageState::Starting),
        ("storage-first-use", StorageState::NeedsConsent),
        ("storage-ready", StorageState::Ready),
        ("storage-lost", StorageState::Lost),
        ("storage-not-writable", StorageState::NotWritable),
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
        "storage-full",
        storage_screen(StorageState::Ready, |s| {
            s.warn = true;
            s.full = true;
            s.free_mb = 0;
        })
        .1,
    ));
    let (mut n, mut ui) = storage_screen(
        StorageState::Working {
            what: StorageJob::Backup,
            pct: 63,
        },
        |_| {},
    );
    n.set_storage(|s| {
        s.state = StorageState::Ready;
        s.backup_full = true;
    });
    ui.sync(&mut n, t);
    out.push(("storage-backup-full-toast", ui));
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
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t); // Include node key
    out.push(("storage-include-key", ui));
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |s| s.other_ids = 2);
    for _ in 0..2 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    key(&mut ui, &mut n, 13, t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, 0, 1, t);
    out.push(("storage-other-identities", ui));
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |s| s.other_ids = 2);
    for _ in 0..4 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    key(&mut ui, &mut n, 13, t);
    out.push(("storage-delete-old-dialog", ui));
    // The overflow setting on, the row focused.
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |_| {});
    for _ in 0..3 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    key(&mut ui, &mut n, 13, t);
    out.push(("storage-overflow-on", ui));

    // Dialogs over Home.
    let dialogs: [(&'static str, StorageState); 6] = [
        ("dialog-first-use", StorageState::NeedsConsent),
        (
            "dialog-rolled-back",
            StorageState::NotReadable(NotReadable::RolledBack),
        ),
        (
            "dialog-not-fat",
            StorageState::NotReadable(NotReadable::NotFat),
        ),
        (
            "dialog-card-full",
            StorageState::NotReadable(NotReadable::Full),
        ),
        ("dialog-card-lost", StorageState::Lost),
        ("dialog-card-not-writable", StorageState::NotWritable),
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

/// The quick settings shade over several screens, with each tile state and confirm.
fn shade_scenarios(out: &mut Vec<(&'static str, Ui)>) {
    let t = 4000;
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', t);
    out.push(("shade-home", ui));

    // The slider focused and moved: the preview is lit, nothing saved yet.
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', t);
    ball(&mut ui, &mut n, 0, 1, t);
    ball(&mut ui, &mut n, -1, 0, t);
    ball(&mut ui, &mut n, -1, 0, t);
    out.push(("shade-slider-preview", ui));

    // Bluetooth off, GPS off, no phone.
    let mut n = FakeNode::sample();
    n.status.ble.enabled = false;
    n.status.ble.connected = false;
    n.touch_status();
    n.put(SettingId::Gps, SettingValue::Bool(false));
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', t);
    ball(&mut ui, &mut n, 1, 0, t);
    out.push(("shade-ble-off-gps-off", ui));

    // Bluetooth on with no phone connected.
    let mut n = FakeNode::sample();
    n.status.ble.connected = false;
    n.touch_status();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', t);
    ball(&mut ui, &mut n, 1, 0, t);
    ball(&mut ui, &mut n, 1, 0, t);
    out.push(("shade-advert-focus", ui));

    // The two confirms, over the shade.
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', t);
    key(&mut ui, &mut n, 13, t);
    out.push(("shade-confirm-ble-off", ui));
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', t);
    ball(&mut ui, &mut n, 1, 0, t);
    ball(&mut ui, &mut n, 1, 0, t);
    key(&mut ui, &mut n, 13, t);
    out.push(("shade-confirm-advert", ui));

    // Over a chat (opened by a swipe, since Q types there) and over the Settings menu.
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, t);
    drag(&mut ui, &mut n, (160, 4), (160, 60), t + 1000, 120);
    out.push(("shade-over-chat", ui));
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'e', t);
    key(&mut ui, &mut n, b'q', t);
    out.push(("shade-over-settings", ui));

    // A node with nothing to offer: only the status line and the hint.
    let mut n = FakeNode::sample();
    n.generic = false;
    n.status.radio.state = RadioState::Fault;
    n.touch_status();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', t);
    out.push(("shade-bare", ui));

    // The page about an app that ended: with an error of its own (the text is the runtime's for
    // the sample app that fails), and by the device.
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    let error = crate::sim_app::sample_error();
    ui.app_front_ended("Bouncer", AppEnd::Error(&error), t);
    out.push(("app-error", ui));
    let mut ui = booted(&mut n);
    ui.app_front_ended("Bouncer", AppEnd::Cause(EndCause::TooLong), t);
    out.push(("app-closed", ui));
    // One that has the screen and has not drawn yet.
    let mut ui = booted(&mut n);
    ui.app_started("Bouncer", Shown::plain(), t);
    out.push(("app-waiting", ui));

    // No battery reading or clock yet, the radio in TX-off (no advert tile).
    let mut n = FakeNode::sample();
    n.status.battery = None;
    n.status.clock = None;
    n.status.radio.state = RadioState::Fault;
    n.touch_status();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', t);
    out.push(("shade-no-battery-no-advert", ui));
}

/// The Sound page after a level was chosen whose sample could not be played.
#[cfg(feature = "apps")]
fn no_sample_picture() -> Vec<u8> {
    let t = 1_000;
    let mut n = FakeNode::sample();
    n.shelf_on = true;
    n.no_sample = true;
    let mut ui = open_setting(&mut n, Page::Sound, SettingId::AppVolume, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, 13, t);
    ui.sync(&mut n, t + 10);
    render_full(&ui)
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
    // The apps of the card.
    #[cfg(feature = "apps")]
    for (name, px) in crate::sim_shelf::captures() {
        std::fs::write(dir.join(std::format!("{name}.png")), to_png(&px, 1))?;
        if big {
            std::fs::write(dir.join(std::format!("{name}@3x.png")), to_png(&px, 3))?;
        }
        names.push(String::from(name));
    }
    // No memory for the sample of a new volume. The answer comes with the results of the apps.
    #[cfg(feature = "apps")]
    {
        let (name, px) = ("settings-sound-no-sample", no_sample_picture());
        std::fs::write(dir.join(std::format!("{name}.png")), to_png(&px, 1))?;
        if big {
            std::fs::write(dir.join(std::format!("{name}@3x.png")), to_png(&px, 3))?;
        }
        names.push(String::from(name));
    }
    // The send page.
    #[cfg(feature = "apps")]
    for (name, px) in crate::sim_send::captures() {
        std::fs::write(dir.join(std::format!("{name}.png")), to_png(&px, 1))?;
        if big {
            std::fs::write(dir.join(std::format!("{name}@3x.png")), to_png(&px, 3))?;
        }
        names.push(String::from(name));
    }
    // An app's own picture is not a state of the UI.
    let (name, px) = ("app-sample", crate::sim_app::sample_picture());
    std::fs::write(dir.join(std::format!("{name}.png")), to_png(&px, 1))?;
    if big {
        std::fs::write(dir.join(std::format!("{name}@3x.png")), to_png(&px, 3))?;
    }
    names.push(String::from(name));
    Ok(names)
}
