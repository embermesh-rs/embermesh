//! The companion's chat handler (`CompanionMesh`'s `BaseChatMesh` overrides): what the mesh
//! hooks do, and the state they share with the protocol dispatch (prefs, the frame outbox, the
//! offline message queue, the ACK and advert-path tables, pending requests).

use core::fmt;

use heapless::{Deque, Vec};
use zeroize::Zeroize;

use meshcore::advert::{ADV_TYPE_CHAT, ADV_TYPE_REPEATER, ADV_TYPE_ROOM, ADV_TYPE_SENSOR};
use meshcore::chat::{
    ChatCtx, ChatHandler, ContactInfo, MAX_TEXT_LEN, OUT_PATH_UNKNOWN, RESP_SERVER_LOGIN_OK,
    default_on_contact_path_recv,
};
use meshcore::companion::{
    AUTO_ADD_CHAT, AUTO_ADD_OVERWRITE_OLDEST, AUTO_ADD_REPEATER, AUTO_ADD_ROOM_SERVER,
    AUTO_ADD_SENSOR, ChannelDataRecv, ChannelMsg, ContactFrame, ContactMsg,
    MAX_CHANNEL_DATA_LENGTH, PUSH_CODE_ADVERT, PUSH_CODE_BINARY_RESPONSE,
    PUSH_CODE_CONTACT_DELETED, PUSH_CODE_CONTACTS_FULL, PUSH_CODE_CONTROL_DATA,
    PUSH_CODE_LOG_RX_DATA, PUSH_CODE_LOGIN_FAIL, PUSH_CODE_LOGIN_SUCCESS, PUSH_CODE_MSG_WAITING,
    PUSH_CODE_NEW_ADVERT, PUSH_CODE_PATH_DISCOVERY_RESPONSE, PUSH_CODE_PATH_UPDATED,
    PUSH_CODE_RAW_DATA, PUSH_CODE_SEND_CONFIRMED, PUSH_CODE_STATUS_RESPONSE,
    PUSH_CODE_TELEMETRY_RESPONSE, PUSH_CODE_TRACE_DATA, path_byte_len, strzcpy,
};
use meshcore::consts::{
    MAX_FRAME_SIZE, MAX_PACKET_PAYLOAD, MAX_PATH_SIZE, PATH_COUNT_MASK, PAYLOAD_TYPE_ACK,
    PAYLOAD_TYPE_RESPONSE, PUB_KEY_SIZE,
};
#[cfg(any(test, feature = "ui-tap"))]
use meshcore::identity::LocalIdentity;
use meshcore::identity::{GroupChannel, Identity};
use meshcore::lpp::CayenneLpp;
use meshcore::mesh::{MeshCtx, MeshHandler};
use meshcore::packet::Packet;
use meshcore::pool::PacketHandle;
use meshcore::transport_key::{TRANSPORT_KEY_SIZE, TransportKey};
use meshcore::txt::{
    TXT_TYPE_CLI_COMMAND, TXT_TYPE_CLI_DATA, TXT_TYPE_PLAIN, TXT_TYPE_SIGNED_PLAIN,
};

use super::blobs::{AdvBlobs, BlobIo};
#[cfg(feature = "crypto-v2")]
use super::crypto_pol::{CryptoPolTable, LastTs};
use super::dmg::DmgTarget;
use super::dmg_host::IntactNote;
use super::find::{Find, HOPS_UNKNOWN, RxInfo, parse_find_me, split_tag};
use super::route_hold::{RouteHold, TextRepeats, route_fingerprint};
use crate::cli::offgrid::offgrid_active;
use crate::ext::timesync::MeshTimeSync;
use crate::link::Frame;
use crate::policy::{ZcConfigSource, ZcPolicyConfig};
use crate::prefs::{DMG_ON, NodePrefs};

/// Offline message queue depth (`CONFIG_ZEPHCORE_OFFLINE_QUEUE_SIZE`, Kconfig default 256).
pub const OFFLINE_QUEUE_SIZE: usize = 256;
/// Bytes one queued message keeps: a whole frame, as upstream (ZephCore cuts at 172, which
/// truncates a maximum-length v3 message).
pub const QUEUED_FRAME_MAX: usize = MAX_FRAME_SIZE;
/// Pending-ACK table size (`ACK_TABLE_SIZE`).
pub const ACK_TABLE_SIZE: usize = 16;
/// Recently heard advert paths (`ADVERT_PATH_TABLE_SIZE`).
pub const ADVERT_PATH_TABLE_SIZE: usize = 16;
/// Frames waiting for the link (replies held while it is busy, and pushes).
pub const OUT_QUEUE_SIZE: usize = 8;

/// A frame waiting for the link.
#[derive(Debug, Clone)]
pub(crate) struct OutFrame {
    pub(crate) frame: Frame,
    /// Which apps it goes to.
    pub(crate) to: OutTo,
}

/// Which apps a queued frame goes to, on a link that serves several at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutTo {
    /// A reply to the app that asked, with copies to the others where they fit; a push to every
    /// app ([`CompanionLink::try_send`](crate::link::CompanionLink::try_send)).
    All,
    /// The app that asked only, whatever its trust
    /// ([`CompanionLink::try_send_private`](crate::link::CompanionLink::try_send_private)).
    Asker,
    /// The app that asked only, and only over a trusted link: it carries a secret
    /// ([`CompanionLink::try_send_trusted`](crate::link::CompanionLink::try_send_trusted)).
    TrustedAsker,
}
/// Remote CLI commands queued for the role.
pub const REMOTE_CLI_QUEUE: usize = 4;
/// Intact messages noted for damaged-packet recovery between two role steps.
pub const DMG_INTACT_QUEUE: usize = 4;
/// Text bytes of an intact message the recovery engine compares (plaintext block 0 holds the
/// timestamp, the flags byte and this much text).
pub const DMG_INTACT_TEXT: usize = 11;
/// Contacts whose last remote CLI timestamp is remembered (replay protection, RAM only).
pub const CLI_REPLAY_SLOTS: usize = 16;
/// `LAZY_WRITE_DELAY_MS`: a substantive contact or channel change is written this long after
/// the last one.
pub const LAZY_WRITE_DELAY_MS: u32 = 5000;
/// `LAZY_WRITE_LIVENESS_MS`: a re-advert of a known contact is written within this.
pub const LAZY_WRITE_LIVENESS_MS: u32 = 3_600_000;
/// Retry of a failed `contacts3` save: after a device error.
pub const CONTACTS_RETRY_MS: u32 = 60_000;
/// Retry of a `contacts3` save that failed with no space: nothing changes until the table does
/// (any change re-arms sooner), so only a slow probe, to spare the flash.
pub const CONTACTS_RETRY_FULL_MS: u32 = 600_000;

/// `REQ_TYPE_GET_TELEMETRY_DATA`.
pub const REQ_TYPE_GET_TELEMETRY_DATA: u8 = 0x03;
/// `TELEM_PERM_BASE`: battery.
pub const TELEM_PERM_BASE: u8 = 0x01;
/// `TELEM_PERM_LOCATION`.
pub const TELEM_PERM_LOCATION: u8 = crate::gps::TELEM_PERM_LOCATION;
/// `TELEM_PERM_ENVIRONMENT`.
pub const TELEM_PERM_ENVIRONMENT: u8 = crate::environment::TELEM_PERM_ENVIRONMENT;
/// `TELEM_MODE_ALLOW_FLAGS`.
const TELEM_MODE_ALLOW_FLAGS: u8 = 1;
/// `TELEM_MODE_ALLOW_ALL`.
const TELEM_MODE_ALLOW_ALL: u8 = 2;
/// `TELEM_CHANNEL_SELF`: LPP channel of this device.
const TELEM_CHANNEL_SELF: u8 = 1;

/// Converts an SNR in dB to the protocol's `int8` quarter-dB (`(int8_t)(snr * 4)`).
pub(crate) fn snr_x4(snr: f32) -> u8 {
    (snr * 4.0) as i8 as u8
}

/// True once `now` is at or past `t` on the wrapping clock.
pub(crate) fn is_due(now: u32, t: u32) -> bool {
    (now.wrapping_sub(t) as i32) >= 0
}

// ---- offline message queue --------------------------------------------------------------------

#[derive(Clone, Copy)]
struct QueuedFrame {
    len: u8,
    buf: [u8; QUEUED_FRAME_MAX],
}

impl QueuedFrame {
    const EMPTY: Self = Self {
        len: 0,
        buf: [0; QUEUED_FRAME_MAX],
    };

    fn bytes(&self) -> &[u8] {
        &self.buf[..usize::from(self.len)]
    }
}

/// Messages waiting for the app (`_offline_queue`): a ring; when full the oldest channel
/// message goes first, else the oldest message.
pub struct OfflineQueue {
    q: [QueuedFrame; OFFLINE_QUEUE_SIZE],
    head: usize,
    count: usize,
    /// Messages ever pushed since boot (the UI notices new ones by this).
    total: u32,
    /// The kind of the last counted message (see [`push`](Self::push)): [`KIND_NONE`] once the
    /// queue empties, else [`KIND_CONTACT`] or [`KIND_CHANNEL`]. Quiet messages leave it alone, so
    /// the UI never reports one as the new mail. A `u8`, not an `Option`, so a blank queue is all
    /// zero bytes.
    last_counted: u8,
}

impl fmt::Debug for OfflineQueue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OfflineQueue")
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

/// [`OfflineQueue`]'s last counted message kinds.
const KIND_NONE: u8 = 0;
const KIND_CONTACT: u8 = 1;
const KIND_CHANNEL: u8 = 2;

/// `isChannelMessage`.
fn is_channel_message(b: &[u8]) -> bool {
    use meshcore::companion::{
        RESP_CODE_CHANNEL_DATA_RECV, RESP_CODE_CHANNEL_MSG_RECV, RESP_CODE_CHANNEL_MSG_RECV_V3,
    };
    matches!(
        b.first(),
        Some(
            &(RESP_CODE_CHANNEL_MSG_RECV_V3
                | RESP_CODE_CHANNEL_MSG_RECV
                | RESP_CODE_CHANNEL_DATA_RECV)
        )
    )
}

impl OfflineQueue {
    pub(crate) const fn new() -> Self {
        Self {
            q: [QueuedFrame::EMPTY; OFFLINE_QUEUE_SIZE],
            head: 0,
            count: 0,
            total: 0,
            last_counted: KIND_NONE,
        }
    }

    /// Queued messages.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Messages ever pushed since boot.
    pub(crate) fn total(&self) -> u32 {
        self.total
    }

    /// Whether the newest counted message is a channel message (`None` if the queue is empty or
    /// holds only quiet messages pushed since it last emptied).
    pub(crate) fn newest_is_channel(&self) -> Option<bool> {
        match self.last_counted {
            _ if self.count == 0 => None,
            KIND_CONTACT => Some(false),
            KIND_CHANNEL => Some(true),
            _ => None,
        }
    }

    /// Whether nothing is queued.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn slot(&self, i: usize) -> usize {
        (self.head + i) % OFFLINE_QUEUE_SIZE
    }

    /// `addToOfflineQueue`. When full, the oldest channel message goes, else the oldest
    /// message. With `keep_head` (the app was handed the head and has not confirmed it) the head
    /// is never the one evicted, so the next confirm drops the message actually delivered.
    pub(crate) fn push(&mut self, data: &[u8], keep_head: bool) {
        self.push_quiet(data, keep_head);
        self.total = self.total.wrapping_add(1);
        self.last_counted = if is_channel_message(data) {
            KIND_CHANNEL
        } else {
            KIND_CONTACT
        };
    }

    /// [`push`](Self::push) without counting the message in [`total`](Self::total): the UI does
    /// not treat it as new mail (no screen wake, no melody). The v-contact's messages go this way,
    /// as ZephCore notifies its UI only for mesh messages.
    pub(crate) fn push_quiet(&mut self, data: &[u8], keep_head: bool) {
        if self.count >= OFFLINE_QUEUE_SIZE {
            let first = usize::from(keep_head);
            let victim = (first..self.count)
                .find(|&i| is_channel_message(self.q[self.slot(i)].bytes()))
                .unwrap_or(first);
            self.remove_at(victim);
        }
        let n = data.len().min(QUEUED_FRAME_MAX);
        let t = self.slot(self.count);
        self.q[t].buf[..n].copy_from_slice(&data[..n]);
        self.q[t].len = n as u8; // at most QUEUED_FRAME_MAX
        self.count += 1;
    }

    /// Removes the `i`th message (0 = oldest), keeping the order of the rest.
    fn remove_at(&mut self, i: usize) {
        if i >= self.count {
            return;
        }
        if i == 0 {
            self.q[self.head].buf.zeroize();
            self.head = (self.head + 1) % OFFLINE_QUEUE_SIZE;
        } else {
            for j in i..self.count - 1 {
                let (to, from) = (self.slot(j), self.slot(j + 1));
                self.q[to] = self.q[from];
            }
            let last = self.slot(self.count - 1);
            self.q[last].buf.zeroize();
        }
        self.count -= 1;
        if self.count == 0 {
            self.last_counted = KIND_NONE;
        }
    }

    /// `peekOfflineMessage`: the oldest message, left in the queue.
    pub(crate) fn peek(&self) -> Option<&[u8]> {
        (self.count > 0).then(|| self.q[self.head].bytes())
    }

    /// `confirmOfflineMessage`: drops the oldest message.
    pub(crate) fn confirm(&mut self) {
        if self.count == 0 {
            return;
        }
        self.q[self.head].buf.zeroize();
        self.head = (self.head + 1) % OFFLINE_QUEUE_SIZE;
        self.count -= 1;
        if self.count == 0 {
            self.last_counted = KIND_NONE;
        }
    }
}

// ---- small tables -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
struct AckEntry {
    expected: u32,
    sent_time: u32,
    pub_key: [u8; PUB_KEY_SIZE],
    active: bool,
    /// Sent over the contact's stored route (ZephCore 1.19.0 route hold).
    direct: bool,
    /// Its wait ran out, and the miss was counted against that route.
    missed: bool,
    /// [`route_fingerprint`] of that route.
    route_fp: u32,
    /// The estimated timeout the app was given.
    wait_ms: u32,
}

impl AckEntry {
    const EMPTY: Self = Self {
        expected: 0,
        sent_time: 0,
        pub_key: [0; PUB_KEY_SIZE],
        active: false,
        direct: false,
        missed: false,
        route_fp: 0,
        wait_ms: 0,
    };
}

/// How a text with a pending ACK went out, for [`CompanionHandler::add_pending_ack`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AckRoute {
    /// Flooded: it proves no stored route.
    Flood,
    /// Sent over the contact's stored route, of this fingerprint, with this wait in ms.
    Direct { route_fp: u32, wait_ms: u32 },
}

/// A recently heard advert's path (`AdvertPath`).
#[derive(Clone, Copy, Debug)]
pub struct AdvertPathEntry {
    /// First 7 bytes of the public key.
    pub pubkey_prefix: [u8; 7],
    /// Encoded path length.
    pub path_len: u8,
    /// Name, NUL padded.
    pub name: [u8; 32],
    /// When it was heard (RTC seconds); 0 = empty slot.
    pub recv_timestamp: u32,
    /// Path bytes.
    pub path: [u8; MAX_PATH_SIZE],
}

impl AdvertPathEntry {
    pub(crate) const EMPTY: Self = Self {
        pubkey_prefix: [0; 7],
        path_len: 0,
        name: [0; 32],
        recv_timestamp: 0,
        path: [0; MAX_PATH_SIZE],
    };
}

/// A remote CLI command waiting to run after the mesh poll.
#[derive(Debug, Clone)]
pub(crate) struct RemoteCli {
    pub(crate) pub_key: [u8; PUB_KEY_SIZE],
    pub(crate) sender_ts: u32,
    pub(crate) text: Vec<u8, MAX_TEXT_LEN>,
    /// How the command was heard, for a find-me reply.
    pub(crate) rx: RxInfo,
    /// Queued only because the sender is on the find allow list: only `find me` may run.
    pub(crate) find_only: bool,
}

/// Requests whose answers are matched in `onContactResponse` (`_pending_*`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingReqs {
    pub(crate) login: u32,
    pub(crate) status: u32,
    pub(crate) telemetry: u32,
    pub(crate) discovery: u32,
    pub(crate) req: u32,
}

impl PendingReqs {
    const NONE: Self = Self {
        login: 0,
        status: 0,
        telemetry: 0,
        discovery: 0,
        req: 0,
    };
}

/// The companion's `BaseChatMesh` side.
pub struct CompanionHandler {
    /// The live prefs.
    pub(crate) prefs: NodePrefs,
    /// A client is connected; pushes are dropped otherwise.
    pub(crate) link_up: bool,
    /// Frames for the link, oldest first.
    pub(crate) out: Deque<OutFrame, OUT_QUEUE_SIZE>,
    pub(crate) offline: OfflineQueue,
    /// The last peeked offline message is not yet acknowledged by the app.
    pub(crate) sync_pending: bool,
    /// The client that the message [`sync_pending`](Self::sync_pending) waits for went to.
    pub(crate) sync_client: Option<crate::link::ClientId>,
    acks: [AckEntry; ACK_TABLE_SIZE],
    /// Routes that delivered a direct text (ZephCore 1.19.0); RAM only.
    pub(crate) route_hold: RouteHold,
    /// Texts received lately, to tell a repeat whose ACK was lost (ZephCore 1.19.0); RAM only.
    text_repeats: TextRepeats,
    pub(crate) advert_paths: [AdvertPathEntry; ADVERT_PATH_TABLE_SIZE],
    /// `adv_blobs`: puts waiting for [`SaveMask::BLOBS`](crate::effects::SaveMask::BLOBS) and
    /// the records changed since the file was last written.
    pub(crate) blobs: AdvBlobs,
    /// The pending share/export and the advert read for it.
    pub(crate) blob_io: BlobIo,
    /// Wall-clock seconds at the start of the current step (the timestamp of a blob put).
    pub(crate) now_secs: u32,
    /// Mesh time sync, fed by the advert hook.
    pub(crate) timesync: MeshTimeSync,
    /// Uptime milliseconds at the start of the current step, for the sync's samples.
    pub(crate) now_ms: u32,
    pub(crate) pending: PendingReqs,
    /// Protocol version the app announced in `CMD_DEVICE_QUERY`.
    pub(crate) app_target_ver: u8,
    /// `_send_scope`: an all-zero key means the default scope.
    pub(crate) send_scope: TransportKey,
    pub(crate) send_scope_force_unscoped: bool,
    /// RSSI of the last frame received (`getLastRSSI`), from `log_rx_raw`.
    pub(crate) last_rssi: f32,
    /// Board readings taken at the start of each step, for telemetry.
    pub(crate) battery_mv: u16,
    pub(crate) temperature_c: Option<f32>,
    /// The GPS's last known position (`gps_get_last_known_position`) while the GPS is on, for
    /// telemetry: latitude and longitude in degrees, altitude in metres.
    pub(crate) gps_have: bool,
    pub(crate) gps_lat: f32,
    pub(crate) gps_lon: f32,
    pub(crate) gps_alt_m: f32,
    /// A telemetry request that asked for the location wants a fresher fix next time.
    pub(crate) gps_fresh: bool,
    /// The board's environment records (`query_sensors` with only `TELEM_PERM_ENVIRONMENT`, so
    /// no GPS record), taken at the start of each step, for telemetry. Raw CayenneLPP bytes in a
    /// `Vec`, not a `TelemetryLpp`: the role's blank must be all zero (`.bss.em_role`), and
    /// `CayenneLpp::new` sets its byte limit.
    pub(crate) env_lpp: Vec<u8, { MAX_PACKET_PAYLOAD - 4 }>,
    pub(crate) cli_queue: Deque<RemoteCli, REMOTE_CLI_QUEUE>,
    /// Messages that arrived intact this poll, for damaged-packet recovery to hide its copies.
    /// Filled only while recovery is on.
    pub(crate) dmg_intact: Deque<IntactNote, DMG_INTACT_QUEUE>,
    /// Last remote CLI timestamp run per contact: `(key prefix, sender_ts, use stamp)`.
    cli_last_ts: [([u8; 8], u32, u32); CLI_REPLAY_SLOTS],
    cli_clock: u32,
    /// Lazy-write deadlines (`_dirty_*_expiry`), wrapping ms.
    pub(crate) dirty_contacts: Option<u32>,
    pub(crate) dirty_channels: Option<u32>,
    /// A `prefs.json` save failed: retry at this deadline (prefs have no lazy write of their own).
    pub(crate) dirty_prefs: Option<u32>,
    /// What last set the clock, for the on-screen clock tag, and the clock then (UNIX seconds).
    time_tag: crate::ui::TimeTag,
    time_tag_at: u32,
    /// A channels or prefs save failed: re-arm the write after this many ms.
    pub(crate) channels_retry: Option<u32>,
    pub(crate) prefs_retry: Option<u32>,
    /// A `/find_acl` save failed: re-arm the write after this many ms, and its deadline. A deny
    /// must not be lost across a reboot.
    pub(crate) find_retry: Option<u32>,
    pub(crate) dirty_find: Option<u32>,
    /// Most contacts the contacts files can still be rewritten with (`None`: no limit known).
    pub(crate) contacts_max: Option<usize>,
    /// A `contacts3` save failed: re-arm the lazy write after this many ms.
    pub(crate) contacts_retry: Option<u32>,
    /// Send `PUSH_CODE_CONTACTS_FULL` on the next step (a save failed with no space).
    pub(crate) full_notify: bool,
    /// The current failure episode was already notified.
    pub(crate) full_notified: bool,
    /// An advert was refused for lack of room; the discovery hook adds the push.
    full_pending: core::cell::Cell<bool>,
    /// Contact count before the current poll, to tell an added contact from a re-advert.
    pub(crate) known_contacts: usize,
    overwrote: bool,
    pub(crate) last_msgwait_ms: u32,
    pub(crate) last_sync_req_ms: u32,
    /// `_vcontact_hold_msgwait`: no MSG_WAITING re-prompt from `CMD_APP_START` until the first
    /// sync completes or the deadline passes.
    pub(crate) hold_msgwait: bool,
    pub(crate) hold_expiry: Option<u32>,
    /// A contact dump is streaming (re-prompts would interleave with it).
    pub(crate) iter_active: bool,
    /// Find-me: the alert, the allow list and the finder's state.
    pub(crate) find: Find,
    /// The crypto policy of each contact and channel (`/crypto_pol`).
    #[cfg(feature = "crypto-v2")]
    pub(crate) crypto: CryptoPolTable,
    /// A `/crypto_pol` save failed: re-arm the write after this many ms, and its deadline.
    #[cfg(feature = "crypto-v2")]
    pub(crate) crypto_retry: Option<u32>,
    #[cfg(feature = "crypto-v2")]
    pub(crate) dirty_crypto: Option<u32>,
    /// The legacy contact a verified v2 payload has just opened for, until the payload is
    /// dispatched. Only a fresh text message then upgrades the contact (see
    /// [`crypto_after_text`](Self::crypto_after_text)); the role clears it after each poll.
    #[cfg(feature = "crypto-v2")]
    pub(crate) v2_pending: Option<[u8; 8]>,
    /// The last message timestamp accepted from recent contacts, for the upgrade check.
    #[cfg(feature = "crypto-v2")]
    last_ts: LastTs,
    /// `/crypto_pol` could not be read at boot. Until the user runs `set crypto reset`, the
    /// table stays empty and is never saved (so the damaged file, which may hold `v2only`
    /// entries, is not silently overwritten), and nothing is upgraded.
    #[cfg(feature = "crypto-v2")]
    pub(crate) crypto_damaged: bool,
    /// What the on-device UI has not drained yet: received messages and matched ACKs.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) ui_tap: crate::ui_tap::TapRing,
    /// The last flooded chat packets this node sent, for the on-device UI's repeat count and
    /// resend.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) ui_sent: crate::ui_tap::SentLog,
    /// The tag of the trace the on-device UI sent and waits for (0: none). The answer is
    /// tapped only when it carries this tag.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) ui_trace_tag: u32,
    /// Moves on every contact or channel table change, so the UI knows to copy them again.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) ui_gen: u32,
    /// Moves when the node gets another identity (see [`Self::note_identity`]).
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) identity_gen: u32,
    /// Contacts evicted from the full table while a card holds the full list (see
    /// [`overflow`](super::overflow)). Inactive and empty unless the platform turned it on.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) ov: super::overflow::Overflow,
    /// Key and timestamp of the verified advert being handled (from the time-sample hook, the
    /// only one that sees the key before the table decides), while the overflow is active.
    #[cfg(any(test, feature = "ui-tap"))]
    ov_seen: Option<([u8; PUB_KEY_SIZE], u32)>,
    /// The advert being handled is from this overflow contact: it is swapped back in.
    #[cfg(any(test, feature = "ui-tap"))]
    ov_swap: core::cell::Cell<Option<[u8; PUB_KEY_SIZE]>>,
    /// The advert being handled is a replay of an overflow contact's: ignored, as a replay of a
    /// table contact is.
    #[cfg(any(test, feature = "ui-tap"))]
    ov_replay: core::cell::Cell<bool>,
    /// The UI changed the overflow preference: the prefs file is saved at the next step.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) ov_save: bool,
    /// What a settings change from the screen left to do (`ui_setting` runs between steps): the
    /// saves its CLI command asked for, done at the next step.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) ui_save: crate::effects::SaveMask,
    /// The screen's `reboot` asked for a restart, done at the next step (a plain flag, not an
    /// `Option<RebootKind>`, so a blank role stays all zero; `reboot` is always a normal one).
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) ui_reboot: bool,
    /// The screen's `poweroff` asked to power off, done at the next step.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) ui_power_off: bool,
    /// The screen's factory reset (`erase`) asked to erase and restart, done at the next step.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) ui_factory_reset: bool,
}

impl fmt::Debug for CompanionHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompanionHandler")
            .field("link_up", &self.link_up)
            .field("out", &self.out.len())
            .field("offline", &self.offline)
            .field("app_target_ver", &self.app_target_ver)
            .finish_non_exhaustive()
    }
}

impl CompanionHandler {
    /// A handler with all-zero prefs and empty tables: every byte zero, so it can sit in `.bss`.
    /// The role's boot loads the real prefs.
    pub(crate) const fn blank() -> Self {
        Self::new(NodePrefs::BLANK)
    }

    /// A handler over `prefs` with empty tables.
    pub(crate) const fn new(prefs: NodePrefs) -> Self {
        Self {
            prefs,
            link_up: false,
            out: Deque::new(),
            offline: OfflineQueue::new(),
            sync_pending: false,
            sync_client: None,
            acks: [AckEntry::EMPTY; ACK_TABLE_SIZE],
            route_hold: RouteHold::new(),
            text_repeats: TextRepeats::new(),
            advert_paths: [AdvertPathEntry::EMPTY; ADVERT_PATH_TABLE_SIZE],
            blobs: AdvBlobs::new(),
            blob_io: BlobIo::new(),
            now_secs: 0,
            // All zero; the role's boot makes it forward-only (companion) and sets the epoch.
            timesync: MeshTimeSync::new(false),
            now_ms: 0,
            pending: PendingReqs::NONE,
            app_target_ver: 0,
            send_scope: TransportKey {
                key: [0; TRANSPORT_KEY_SIZE],
            },
            send_scope_force_unscoped: false,
            last_rssi: 0.0,
            battery_mv: 0,
            temperature_c: None,
            gps_have: false,
            gps_lat: 0.0,
            gps_lon: 0.0,
            gps_alt_m: 0.0,
            gps_fresh: false,
            env_lpp: Vec::new(),
            cli_queue: Deque::new(),
            dmg_intact: Deque::new(),
            cli_last_ts: [([0; 8], 0, 0); CLI_REPLAY_SLOTS],
            cli_clock: 0,
            dirty_contacts: None,
            contacts_max: None,
            contacts_retry: None,
            full_notify: false,
            full_notified: false,
            full_pending: core::cell::Cell::new(false),
            dirty_channels: None,
            dirty_prefs: None,
            time_tag: crate::ui::TimeTag::Local,
            time_tag_at: 0,
            channels_retry: None,
            prefs_retry: None,
            find_retry: None,
            dirty_find: None,
            known_contacts: 0,
            overwrote: false,
            last_msgwait_ms: 0,
            last_sync_req_ms: 0,
            hold_msgwait: false,
            hold_expiry: None,
            iter_active: false,
            find: Find::new(),
            #[cfg(feature = "crypto-v2")]
            crypto: CryptoPolTable::new(),
            #[cfg(feature = "crypto-v2")]
            crypto_retry: None,
            #[cfg(feature = "crypto-v2")]
            dirty_crypto: None,
            #[cfg(feature = "crypto-v2")]
            v2_pending: None,
            #[cfg(feature = "crypto-v2")]
            last_ts: LastTs::new(),
            #[cfg(feature = "crypto-v2")]
            crypto_damaged: false,
            #[cfg(any(test, feature = "ui-tap"))]
            ui_tap: crate::ui_tap::TapRing::new(),
            #[cfg(any(test, feature = "ui-tap"))]
            ui_sent: crate::ui_tap::SentLog::new(),
            #[cfg(any(test, feature = "ui-tap"))]
            ui_trace_tag: 0,
            #[cfg(any(test, feature = "ui-tap"))]
            ui_gen: 0,
            #[cfg(any(test, feature = "ui-tap"))]
            identity_gen: 0,
            #[cfg(any(test, feature = "ui-tap"))]
            ov: super::overflow::Overflow::new(0),
            #[cfg(any(test, feature = "ui-tap"))]
            ov_seen: None,
            #[cfg(any(test, feature = "ui-tap"))]
            ov_swap: core::cell::Cell::new(None),
            #[cfg(any(test, feature = "ui-tap"))]
            ov_replay: core::cell::Cell::new(false),
            #[cfg(any(test, feature = "ui-tap"))]
            ov_save: false,
            #[cfg(any(test, feature = "ui-tap"))]
            ui_save: crate::effects::SaveMask::NONE,
            #[cfg(any(test, feature = "ui-tap"))]
            ui_reboot: false,
            #[cfg(any(test, feature = "ui-tap"))]
            ui_power_off: false,
            #[cfg(any(test, feature = "ui-tap"))]
            ui_factory_reset: false,
        }
    }

    /// The live prefs.
    pub fn prefs(&self) -> &NodePrefs {
        &self.prefs
    }

    /// Records what set the clock (`rtc_now`: the clock after the set).
    pub(crate) fn note_time_source(&mut self, tag: crate::ui::TimeTag, rtc_now: u32) {
        self.time_tag = tag;
        self.time_tag_at = rtc_now;
    }

    /// Fills the message fields, the link flag and the clock tag of a UI snapshot.
    pub(crate) fn ui_fill(&self, out: &mut crate::ui::UiSnap, rtc_now: u32) {
        use crate::ui::{MsgKind, TIME_TAG_FRESH_S};
        // An outside sync shows only while it is fresh; after that the clock is local.
        out.time_tag = if rtc_now.wrapping_sub(self.time_tag_at) <= TIME_TAG_FRESH_S {
            self.time_tag
        } else {
            crate::ui::TimeTag::Local
        };
        out.unread = u16::try_from(self.offline.len()).unwrap_or(u16::MAX);
        out.queued_total = self.offline.total();
        out.newest = match self.offline.newest_is_channel() {
            None => MsgKind::None,
            Some(true) => MsgKind::Channel,
            Some(false) => MsgKind::Contact,
        };
        out.app_connected = self.link_up;
    }

    /// Messages waiting for the app.
    pub fn offline_queue_len(&self) -> usize {
        self.offline.len()
    }

    // ---- frames to the app --------------------------------------------------------------

    /// Queues a reply (`writeFrame`). False when nobody is connected or the outbox is full; the
    /// caller then retries or gives up as ZephCore does.
    pub(crate) fn reply(&mut self, frame: &[u8]) -> bool {
        self.queue_out(frame, OutTo::All)
    }

    /// Queues a reply that carries a secret (the private key, the WiFi password, the Bluetooth
    /// PIN, a signature): it goes to the asking app only, and only over a trusted link
    /// ([`CompanionLink::try_send_trusted`]); never a copy to another app, never to a TCP client.
    /// (The key a TCP app may export with `wifi.keyexport` on goes by
    /// [`reply_private`](Self::reply_private).)
    ///
    /// [`CompanionLink::try_send_trusted`]: crate::link::CompanionLink::try_send_trusted
    pub(crate) fn reply_secret(&mut self, frame: &[u8]) -> bool {
        self.queue_out(frame, OutTo::TrustedAsker)
    }

    /// Queues a reply for the asking app alone, whatever its trust (the start of the contact
    /// dump, and the private key a TCP app asked for with `wifi.keyexport` on): never a copy to
    /// another app ([`CompanionLink::try_send_private`]).
    ///
    /// [`CompanionLink::try_send_private`]: crate::link::CompanionLink::try_send_private
    pub(crate) fn reply_private(&mut self, frame: &[u8]) -> bool {
        self.queue_out(frame, OutTo::Asker)
    }

    fn queue_out(&mut self, frame: &[u8], to: OutTo) -> bool {
        if !self.link_up || frame.is_empty() || frame.len() > MAX_FRAME_SIZE {
            return false;
        }
        match Frame::from_slice(frame) {
            Ok(frame) => self.out.push_back(OutFrame { frame, to }).is_ok(),
            Err(_) => false,
        }
    }

    /// Queues a push (`sendPush`): lossy, only while an app is listening; data past one frame
    /// is cut.
    pub(crate) fn push(&mut self, frame: &[u8]) {
        let n = frame.len().min(MAX_FRAME_SIZE);
        self.reply(&frame[..n]);
    }

    pub(crate) fn ok(&mut self) {
        self.reply(&[meshcore::companion::RESP_CODE_OK]);
    }

    pub(crate) fn err(&mut self, code: u8) {
        self.reply(&[meshcore::companion::RESP_CODE_ERR, code]);
    }

    /// Drops every frame not yet handed to the link, wiping them.
    pub(crate) fn clear_out(&mut self) {
        while let Some(mut f) = self.out.pop_front() {
            f.frame.zeroize();
        }
    }

    /// `pushMsgWaiting`.
    pub(crate) fn push_msg_waiting(&mut self, now: u32) {
        self.last_msgwait_ms = now;
        self.push(&[PUSH_CODE_MSG_WAITING]);
    }

    /// `vcontactMsgWaitHeld` without the v-contact: a live dump or the post-APP_START latch.
    pub(crate) fn msg_wait_held(&mut self, now: u32) -> bool {
        if self.iter_active {
            return true;
        }
        if !self.hold_msgwait {
            return false;
        }
        if let Some(t) = self.hold_expiry
            && is_due(now, t)
        {
            self.hold_msgwait = false;
            self.hold_expiry = None;
            return false;
        }
        true
    }

    // ---- lazy writes --------------------------------------------------------------------

    /// `markContactsDirty`.
    pub(crate) fn mark_contacts_dirty(&mut self, now: u32, substantive: bool) {
        #[cfg(any(test, feature = "ui-tap"))]
        {
            self.ui_gen = self.ui_gen.wrapping_add(1);
        }
        if substantive {
            self.dirty_contacts = Some(now.wrapping_add(LAZY_WRITE_DELAY_MS));
        } else if self.dirty_contacts.is_none() {
            self.dirty_contacts = Some(now.wrapping_add(LAZY_WRITE_LIVENESS_MS));
        }
    }

    /// Drops a room refusal no discovery hook consumed (start of each poll).
    pub(crate) fn clear_full_pending(&self) {
        self.full_pending.set(false);
    }

    /// Whether the contacts file could still be saved with `count + 1` contacts.
    pub(crate) fn contacts_room(&self, count: usize) -> bool {
        self.contacts_max.is_none_or(|m| count < m)
    }

    /// `new` takes the place of the identity `old`: a card's store belongs to one identity.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) fn note_identity(&mut self, old: &LocalIdentity, new: &LocalIdentity) {
        // The whole private key, as in the store's root key.
        if old.to_storage()[..] != new.to_storage()[..] {
            self.identity_gen = self.identity_gen.wrapping_add(1);
        }
    }

    /// Whether the contact overflow works: the preference is on and the card's contacts were
    /// loaded. With the preference off the loaded contacts stay as they are (they are still
    /// listed in the card snapshot) and every hook behaves as MeshCore's does.
    #[cfg(any(test, feature = "ui-tap"))]
    pub(crate) fn ov_on(&self) -> bool {
        self.prefs.contact_overflow != 0 && self.ov.is_active()
    }

    /// The overflow's say on the advert being handled: `Some(true)` swaps a known overflow
    /// contact back in (whatever the auto-add filter), `Some(false)` refuses it (a replayed
    /// advert, or no room in the contacts file), `None` leaves it to the normal rules.
    #[cfg(any(test, feature = "ui-tap"))]
    fn overflow_advert(&self) -> Option<bool> {
        if !self.ov_on() {
            return None;
        }
        let (key, ts) = self.ov_seen?;
        let r = self.ov.get(&key)?;
        let at = super::overflow::rec::LAST_ADVERT;
        let last = u32::from_le_bytes([r[at], r[at + 1], r[at + 2], r[at + 3]]);
        if ts <= last {
            self.ov_replay.set(true);
            return Some(false);
        }
        if !self.contacts_room(self.known_contacts) {
            self.full_pending.set(true);
            return Some(false);
        }
        self.ov_swap.set(Some(key));
        Some(true)
    }

    /// The overflow contact `key` was just added back to the table from its advert: takes its
    /// record out of the overflow and restores what the advert does not carry (flags, path,
    /// sync watermark).
    #[cfg(any(test, feature = "ui-tap"))]
    fn overflow_swap_in(&mut self, ctx: &mut ChatCtx<'_, '_>, key: &[u8; PUB_KEY_SIZE]) {
        use super::overflow::rec;
        let Some(r) = self.ov.take(key) else { return };
        let Some(c) = ctx.tables().lookup_contact_by_pub_key(key, PUB_KEY_SIZE) else {
            // Not in the table after all: keep it in the overflow.
            self.ov.insert(r);
            return;
        };
        c.flags = r[rec::FLAGS];
        let s = rec::SYNC_SINCE;
        c.sync_since = u32::from_le_bytes([r[s], r[s + 1], r[s + 2], r[s + 3]]);
        c.out_path_len = r[rec::OUT_PATH_LEN];
        let n = c.out_path.len();
        c.out_path
            .copy_from_slice(&r[rec::OUT_PATH..rec::OUT_PATH + n]);
    }

    /// `markChannelsDirty`.
    pub(crate) fn mark_channels_dirty(&mut self, now: u32) {
        #[cfg(any(test, feature = "ui-tap"))]
        {
            self.ui_gen = self.ui_gen.wrapping_add(1);
        }
        self.dirty_channels = Some(now.wrapping_add(LAZY_WRITE_DELAY_MS));
    }

    // ---- ACKs ---------------------------------------------------------------------------

    /// `addPendingAck`: a free slot, else the one waiting longest. `route` says whether the
    /// text went over the contact's stored route, which a matching ACK then proves.
    pub(crate) fn add_pending_ack(
        &mut self,
        expected: u32,
        pub_key: [u8; PUB_KEY_SIZE],
        route: AckRoute,
        now: u32,
    ) {
        let idx = match self.acks.iter().position(|a| !a.active) {
            Some(i) => i,
            None => {
                let mut idx = 0;
                for i in 1..ACK_TABLE_SIZE {
                    if (self.acks[i]
                        .sent_time
                        .wrapping_sub(self.acks[idx].sent_time) as i32)
                        < 0
                    {
                        idx = i;
                    }
                }
                idx
            }
        };
        let (direct, route_fp, wait_ms) = match route {
            AckRoute::Flood => (false, 0, 0),
            AckRoute::Direct { route_fp, wait_ms } => (true, route_fp, wait_ms),
        };
        self.acks[idx] = AckEntry {
            expected,
            sent_time: now,
            pub_key,
            active: true,
            direct,
            missed: false,
            route_fp,
            wait_ms,
        };
    }

    /// `countMissedAcks`: a direct text whose wait ran out without an ACK counts once against
    /// the route it was sent over. The entry stays, so a late ACK is still confirmed. Run after
    /// each mesh poll, as ZephCore runs it after the mesh loop.
    pub(crate) fn count_missed_acks(&mut self, now: u32) {
        for e in self.acks.iter_mut() {
            if !e.active || !e.direct || e.missed || now.wrapping_sub(e.sent_time) < e.wait_ms {
                continue;
            }
            e.missed = true;
            // Keyed by public key, not ZephCore's table index, on purpose: if the table is
            // compacted while the ACK is pending, the miss is never charged to another contact.
            // A miss for a contact no longer held changes nothing.
            self.route_hold.missed(&e.pub_key, e.route_fp);
        }
    }

    /// When the next direct text's wait runs out, so its miss is counted on time.
    pub(crate) fn ack_wait_deadline(&self, now: u32) -> Option<u32> {
        self.acks
            .iter()
            .filter(|e| e.active && e.direct && !e.missed)
            .map(|e| e.sent_time.wrapping_add(e.wait_ms))
            .min_by_key(|t| t.wrapping_sub(now) as i32)
    }

    fn find_and_remove_ack(&mut self, ack: u32) -> Option<AckEntry> {
        let e = self
            .acks
            .iter_mut()
            .find(|a| a.active && a.expected == ack)?;
        e.active = false;
        Some(*e)
    }

    // ---- remote CLI replay ----------------------------------------------------------------

    /// Whether a remote CLI command from `key` stamped `ts` is new: later than the last one run
    /// from that contact. Timestamp 0 is never accepted (the CLI reads it as local).
    pub(crate) fn cli_ts_fresh(&self, key: &[u8; PUB_KEY_SIZE], ts: u32) -> bool {
        ts != 0
            && self
                .cli_last_ts
                .iter()
                .find(|e| e.2 != 0 && e.0 == key[..8])
                .is_none_or(|e| ts > e.1)
    }

    /// Records that a command stamped `ts` from `key` ran. When the table is full the least
    /// recently used contact is forgotten.
    pub(crate) fn note_cli_ts(&mut self, key: &[u8; PUB_KEY_SIZE], ts: u32) {
        self.cli_clock = self.cli_clock.wrapping_add(1).max(1);
        let clock = self.cli_clock;
        let i = self
            .cli_last_ts
            .iter()
            .position(|e| e.2 != 0 && e.0 == key[..8])
            .or_else(|| self.cli_last_ts.iter().position(|e| e.2 == 0))
            .or_else(|| {
                (0..CLI_REPLAY_SLOTS).max_by_key(|&i| clock.wrapping_sub(self.cli_last_ts[i].2))
            })
            .unwrap_or(0);
        let mut prefix = [0u8; 8];
        prefix.copy_from_slice(&key[..8]);
        self.cli_last_ts[i] = (prefix, ts, clock);
    }

    /// How `pkt` from `contact` was heard: the RSSI of the frame just received, its SNR, and
    /// its hop count (flood: the path it carries; direct: our out path to the contact).
    fn rx_info(&self, contact: &ContactInfo, pkt: &Packet) -> RxInfo {
        let hops = if pkt.is_route_flood() {
            pkt.path_hash_count()
        } else if contact.out_path_len == OUT_PATH_UNKNOWN {
            HOPS_UNKNOWN
        } else {
            contact.out_path_len & PATH_COUNT_MASK
        };
        RxInfo {
            // A float-to-int `as` saturates; RSSI is far inside i16.
            rssi: self.last_rssi as i16,
            snr_q4: snr_x4(pkt.snr()) as i8,
            hops,
        }
    }

    // ---- advert paths -------------------------------------------------------------------

    /// The advert path table (what `getRecentlyHeard` scans).
    pub(crate) fn advert_paths(&self) -> &[AdvertPathEntry] {
        &self.advert_paths
    }

    /// `findAdvertPath`.
    pub(crate) fn find_advert_path(&self, prefix: &[u8]) -> Option<&AdvertPathEntry> {
        let n = prefix.len().min(7);
        self.advert_paths
            .iter()
            .find(|a| a.recv_timestamp != 0 && a.pubkey_prefix[..n] == prefix[..n])
    }

    // ---- sending ------------------------------------------------------------------------

    /// `sendFloodScoped(TransportKey)`: unscoped for a null key, else with its transport code.
    pub(crate) fn send_flood_with_scope(
        &self,
        ctx: &mut MeshCtx<'_>,
        scope: &TransportKey,
        pkt: PacketHandle,
        delay_ms: u32,
    ) {
        let hash_size = self.prefs.path_hash_mode.wrapping_add(1);
        if scope.is_null() {
            ctx.send_flood(pkt, None, delay_ms, hash_size);
        } else {
            let code = scope.calc_packet_code(ctx.packet(&pkt));
            ctx.send_flood(pkt, Some([code, 0]), delay_ms, hash_size);
        }
    }

    /// The default-scope key from the prefs.
    pub(crate) fn default_scope(&self) -> TransportKey {
        TransportKey {
            key: self.prefs.default_scope_key,
        }
    }

    /// `sendFloodScopedDefault`.
    #[cfg(not(any(test, feature = "ui-tap")))]
    fn send_flood_scoped_default(&self, ctx: &mut MeshCtx<'_>, pkt: PacketHandle, delay_ms: u32) {
        let scope = if self.send_scope_force_unscoped {
            TransportKey::default()
        } else if self.send_scope.is_null() {
            self.default_scope()
        } else {
            self.send_scope
        };
        self.send_flood_with_scope(ctx, &scope, pkt, delay_ms);
    }

    /// `sendFloodScopedDefault`, which also remembers a chat packet before it is queued, for the
    /// on-device UI's repeat count and resend.
    #[cfg(any(test, feature = "ui-tap"))]
    fn send_flood_scoped_default(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        pkt: PacketHandle,
        delay_ms: u32,
    ) {
        let scope = if self.send_scope_force_unscoped {
            TransportKey::default()
        } else if self.send_scope.is_null() {
            self.default_scope()
        } else {
            self.send_scope
        };
        if crate::ui_tap::SentLog::is_chat(ctx.packet(&pkt).payload_type()) {
            let size = self.prefs.path_hash_mode.wrapping_add(1);
            let codes = (!scope.is_null()).then(|| [scope.calc_packet_code(ctx.packet(&pkt)), 0]);
            let built = ctx.packet(&pkt).clone();
            self.ui_sent.record(&built, codes, size);
        }
        self.send_flood_with_scope(ctx, &scope, pkt, delay_ms);
    }

    // ---- messages -----------------------------------------------------------------------

    /// `queueMessage`.
    fn queue_message(
        &mut self,
        contact: &ContactInfo,
        txt_type: u8,
        pkt: &Packet,
        sender_timestamp: u32,
        extra: &[u8],
        text: &[u8],
    ) {
        let mut data = [0u8; MAX_FRAME_SIZE];
        let ne = extra.len().min(data.len());
        data[..ne].copy_from_slice(&extra[..ne]);
        let nt = text.len().min(data.len() - ne);
        data[ne..ne + nt].copy_from_slice(&text[..nt]);
        let mut prefix = [0u8; 6];
        prefix.copy_from_slice(&contact.id.pub_key[..6]);
        let msg = ContactMsg {
            v3: self.app_target_ver >= 3,
            snr_x4: snr_x4(pkt.snr()) as i8,
            sender_prefix: prefix,
            path_len: if pkt.is_route_flood() {
                pkt.path_len
            } else {
                OUT_PATH_UNKNOWN
            },
            txt_type,
            timestamp: sender_timestamp,
            data: &data[..ne + nt],
        };
        let mut frame = [0u8; MAX_FRAME_SIZE];
        if let Some(n) = msg.encode(&mut frame) {
            self.offline.push(&frame[..n], self.sync_pending);
        }
        #[cfg(any(test, feature = "ui-tap"))]
        self.ui_tap.push_msg(
            crate::ui_tap::TapFrom::Contact(msg.sender_prefix),
            txt_type,
            sender_timestamp,
            msg.path_len,
            msg.snr_x4,
            text,
        );
        #[cfg(any(test, feature = "ui-tap"))]
        self.ui_tap
            .note_rx(Self::tap_path(pkt), self.last_rssi as i16);
    }

    /// Taps the answer to the trace the on-device UI sent: per hop, the first (up to 3) bytes of
    /// its hash and the SNR it heard the packet at. `path_sz` is the trace's `flags & 3` (a hash
    /// is `1 << path_sz` bytes); `hashes` is the whole planned path.
    #[cfg(any(test, feature = "ui-tap"))]
    fn tap_trace(&mut self, tag: u32, path_sz: u8, snrs: &[u8], hashes: &[u8], end_snr_x4: i8) {
        use crate::ui_tap::{TAP_TRACE_HOPS, TapTrace};
        let full = 1usize << path_sz;
        let keep = full.min(3);
        let mut t = TapTrace {
            tag,
            size: keep as u8, // at most 3
            hops: 0,
            hashes: [0; TAP_TRACE_HOPS * 3],
            snrs: [0; TAP_TRACE_HOPS],
            end_snr_x4,
        };
        for (i, h) in hashes.chunks_exact(full).take(TAP_TRACE_HOPS).enumerate() {
            t.hashes[i * keep..(i + 1) * keep].copy_from_slice(&h[..keep]);
            t.snrs[i] = snrs.get(i).map_or(0, |&b| b as i8);
            t.hops += 1;
        }
        self.ui_tap.push_trace(t);
    }

    /// The flood path of `pkt` as the UI tap keeps it (empty for a direct packet).
    #[cfg(any(test, feature = "ui-tap"))]
    fn tap_path(pkt: &Packet) -> &[u8] {
        if pkt.is_route_flood() {
            &pkt.path[..pkt.path_byte_len().min(pkt.path.len())]
        } else {
            &[]
        }
    }

    /// Notes a message that passed its MAC and was queued for the app, so damaged copies of it
    /// are hidden. Only while recovery is on; the oldest note goes when the queue is full.
    fn note_intact(&mut self, target: DmgTarget, ts: u32, text: &[u8]) {
        if self.prefs.dmg & DMG_ON == 0 {
            return;
        }
        if self.dmg_intact.is_full()
            && let Some(mut old) = self.dmg_intact.pop_front()
        {
            old.text.zeroize();
        }
        let text = meshcore::txt::c_str(text);
        let n = text.len().min(DMG_INTACT_TEXT);
        let mut note = IntactNote {
            target,
            ts,
            len: n as u8, // at most DMG_INTACT_TEXT
            text: [0; DMG_INTACT_TEXT],
        };
        note.text[..n].copy_from_slice(&text[..n]);
        // Cannot fail: a slot was freed above.
        let _ = self.dmg_intact.push_back(note);
        note.text.zeroize();
    }

    /// Queues one v-contact message (`queueMessage` with no packet: SNR 0, no path), quietly
    /// (see [`OfflineQueue::push_quiet`]).
    pub(crate) fn queue_vcontact_text(&mut self, prefix: [u8; 6], timestamp: u32, text: &[u8]) {
        let msg = ContactMsg {
            v3: self.app_target_ver >= 3,
            snr_x4: 0,
            sender_prefix: prefix,
            path_len: OUT_PATH_UNKNOWN,
            txt_type: TXT_TYPE_PLAIN,
            timestamp,
            data: text,
        };
        let mut frame = [0u8; MAX_FRAME_SIZE];
        if let Some(n) = msg.encode(&mut frame) {
            self.offline.push_quiet(&frame[..n], self.sync_pending);
        }
        // The text can be a CLI reply holding a key or a password: only the queue keeps it.
        frame.zeroize();
    }

    /// `appendSelfTelemetry`: battery, the GPS position (a real fix only, with
    /// `TELEM_PERM_LOCATION`), the board's environment sensors (with `TELEM_PERM_ENVIRONMENT`),
    /// then the MCU temperature. A location request also asks for a
    /// fresher fix, so the next one is current.
    pub(crate) fn self_telemetry(&mut self, permissions: u8, out: &mut [u8]) -> usize {
        let mut lpp = CayenneLpp::<{ MAX_PACKET_PAYLOAD - 4 }>::new();
        let _ = lpp.add_voltage(TELEM_CHANNEL_SELF, f32::from(self.battery_mv) / 1000.0);
        if permissions & TELEM_PERM_LOCATION != 0 {
            if self.gps_have {
                let _ = lpp.add_gps(
                    TELEM_CHANNEL_SELF,
                    self.gps_lat,
                    self.gps_lon,
                    self.gps_alt_m,
                );
            }
            self.gps_fresh = true;
        }
        // The telemetry so far, then the board's sensors (`sensors.querySensors`) after the GPS
        // record. The cache holds the environment records only, so the GPS is not added twice.
        // `CayenneLpp` has no raw append, so the records are copied whole into `buf`.
        const CAP: usize = MAX_PACKET_PAYLOAD - 4;
        let mut buf = [0u8; CAP];
        let head = lpp.as_bytes();
        let mut n = head.len();
        buf[..n].copy_from_slice(head);
        if permissions & TELEM_PERM_ENVIRONMENT != 0 {
            let src = &self.env_lpp[..];
            let mut i = 0;
            while i + 2 <= src.len() {
                let end = i + 2 + meshcore::lpp::LppData::data_size(src[i + 1]);
                if end > src.len() || n + (end - i) > CAP {
                    break;
                }
                buf[n..n + end - i].copy_from_slice(&src[i..end]);
                n += end - i;
                i = end;
            }
        }
        if let Some(t) = self.temperature_c
            && !t.is_nan()
        {
            let mut tl = CayenneLpp::<4>::new();
            if tl.add_temperature(TELEM_CHANNEL_SELF, t).is_ok() && n + tl.len() <= CAP {
                buf[n..n + tl.len()].copy_from_slice(tl.as_bytes());
                n += tl.len();
            }
        }
        let n = n.min(out.len());
        out[..n].copy_from_slice(&buf[..n]);
        n
    }

    /// Pushes `code, 0, data` truncated to `cap` bytes in all (`rsp[128]` / `MAX_FRAME_SIZE`).
    fn push_prefixed(&mut self, code: u8, head: &[u8], data: &[u8], cap: usize) {
        let mut rsp = [0u8; MAX_FRAME_SIZE];
        rsp[0] = code;
        rsp[1] = 0;
        let mut i = 2;
        rsp[i..i + head.len()].copy_from_slice(head);
        i += head.len();
        let n = data.len().min(cap.min(MAX_FRAME_SIZE) - i);
        rsp[i..i + n].copy_from_slice(&data[..n]);
        i += n;
        self.push(&rsp[..i]);
    }
}

/// The crypto policy hooks' helpers (experimental `crypto-v2` feature).
#[cfg(feature = "crypto-v2")]
impl CompanionHandler {
    /// The policy of a contact. Only a chat contact has one: a repeater, room server or sensor
    /// accepts only v1 (logins included), so it is always legacy, whatever the table holds.
    pub(crate) fn contact_policy(&self, contact: &ContactInfo) -> meshcore::envelope::CryptoPolicy {
        use super::crypto_pol::{PeerKind, contact_key};
        if contact.adv_type != ADV_TYPE_CHAT {
            return meshcore::envelope::CryptoPolicy::Legacy;
        }
        self.crypto
            .get(PeerKind::Contact, &contact_key(&contact.id.pub_key))
    }

    /// The policy of a channel.
    pub(crate) fn channel_policy(&self, ch: &GroupChannel) -> meshcore::envelope::CryptoPolicy {
        use super::crypto_pol::{PeerKind, channel_key};
        self.crypto.get(PeerKind::Channel, &channel_key(&ch.secret))
    }

    /// After a text message from `contact` stamped `ts` was accepted (the chat layer has
    /// verified and dispatched it): notes its timestamp and, when it arrived under v2 from a
    /// legacy contact (`v2_pending`), upgrades the contact to v2, but only if the message is
    /// fresh ([`fresh_for_upgrade`](super::crypto_pol::fresh_for_upgrade)): a valid clock, a
    /// timestamp near it and newer than the last one accepted from that contact. So a recorded
    /// v2 packet, replayed or reflected later, does not upgrade anyone.
    ///
    /// Only timestamps near a valid clock are noted, so a single message with a far-future
    /// timestamp cannot block later upgrades.
    fn crypto_after_text(&mut self, ctx: &mut ChatCtx<'_, '_>, contact: &ContactInfo, ts: u32) {
        use super::crypto_pol::{UPGRADE_WINDOW_S, contact_key, fresh_for_upgrade};
        let key = contact_key(&contact.id.pub_key);
        let pending = self.v2_pending.take() == Some(key);
        let rtc = ctx.mesh().rtc().now();
        let clock_valid = rtc >= self.timesync.build_epoch();
        let newer = self.last_ts.is_newer(&key, ts);
        let fresh = fresh_for_upgrade(clock_valid, rtc, ts, newer);
        if clock_valid && rtc.abs_diff(ts) <= UPGRADE_WINDOW_S {
            self.last_ts.note(&key, ts);
        }
        if pending && fresh && !self.crypto_damaged {
            // False (no change) for a pinned contact or a full table.
            self.crypto.auto_upgrade(&key);
        }
    }
}

impl ZcConfigSource for CompanionHandler {
    fn zc_config(&self) -> ZcPolicyConfig {
        ZcPolicyConfig::from_prefs(&self.prefs, Some((20, 150)))
    }
    // Half the pool: the app's messages come first, and repeating is an off-grid extra.
    fn forward_reserve(&self, pool: usize) -> usize {
        pool / 2
    }
}

impl MeshHandler for CompanionHandler {
    /// Every received packet comes through here before it is handled: the advert key noted for
    /// the overflow belongs to one advert only, so it is forgotten here. The packet's header
    /// facts (no payload) go to the on-device UI's packet log; `log_rx_raw` ran just before
    /// with the same frame, so `last_rssi` is this packet's.
    #[cfg(any(test, feature = "ui-tap"))]
    fn log_rx(&mut self, p: &Packet, _len: usize, _score: f32) {
        self.ov_seen = None;
        if let Some(h) = self.ui_sent.heard(p) {
            self.ui_tap.push_heard(h);
        }
        let t = p.payload_type();
        let n = usize::from(p.payload_len).min(p.payload.len());
        self.ui_tap.push_packet(crate::ui_tap::TapPacket {
            payload_type: t,
            from: crate::ui_tap::TapPacket::sender_of(t, &p.payload[..n]),
            hops: p.path_hash_count(),
            snr_x4: p.snr_q4,
            // A float-to-int `as` saturates; RSSI is far inside i16.
            rssi_dbm: self.last_rssi as i16,
            time: (self.now_secs >= self.timesync.build_epoch()).then_some(self.now_secs),
        });
    }

    fn allow_packet_forward(&mut self, _ctx: &mut MeshCtx<'_>, _p: &Packet) -> bool {
        offgrid_active(&self.prefs)
    }

    fn extra_ack_transmit_count(&self) -> u8 {
        self.prefs.multi_acks
    }

    fn log_rx_raw(&mut self, snr: f32, rssi: f32, raw: &[u8]) {
        self.last_rssi = rssi;
        if raw.len() + 3 > MAX_FRAME_SIZE {
            return;
        }
        let mut buf = [0u8; MAX_FRAME_SIZE];
        buf[0] = PUSH_CODE_LOG_RX_DATA;
        buf[1] = snr_x4(snr);
        buf[2] = rssi as i8 as u8;
        buf[3..3 + raw.len()].copy_from_slice(raw);
        self.push(&buf[..3 + raw.len()]);
    }

    fn on_trace_recv(
        &mut self,
        _ctx: &mut MeshCtx<'_>,
        p: &Packet,
        tag: u32,
        auth: u32,
        flags: u8,
        snrs: &[u8],
        hashes: &[u8],
    ) {
        let path_len = hashes.len().min(usize::from(u8::MAX));
        let path_sz = flags & 0x03;
        let n_snr = path_len >> path_sz;
        if 12 + path_len + n_snr + 1 > MAX_FRAME_SIZE {
            return;
        }
        let mut buf = [0u8; MAX_FRAME_SIZE];
        buf[0] = PUSH_CODE_TRACE_DATA;
        buf[2] = path_len as u8;
        buf[3] = flags;
        buf[4..8].copy_from_slice(&tag.to_le_bytes());
        buf[8..12].copy_from_slice(&auth.to_le_bytes());
        let mut i = 12;
        buf[i..i + path_len].copy_from_slice(&hashes[..path_len]);
        i += path_len;
        for k in 0..n_snr {
            buf[i] = snrs.get(k).copied().unwrap_or(0);
            i += 1;
        }
        buf[i] = snr_x4(p.snr());
        i += 1;
        self.push(&buf[..i]);
        #[cfg(any(test, feature = "ui-tap"))]
        if self.ui_trace_tag != 0 && self.ui_trace_tag == tag {
            self.ui_trace_tag = 0;
            self.tap_trace(
                tag,
                path_sz,
                snrs,
                &hashes[..path_len],
                snr_x4(p.snr()) as i8,
            );
        }
    }

    fn on_control_data_recv(&mut self, _ctx: &mut MeshCtx<'_>, p: &Packet) {
        let pl = usize::from(p.payload_len).min(p.payload.len());
        if pl + 4 > MAX_FRAME_SIZE {
            return;
        }
        let mut buf = [0u8; MAX_FRAME_SIZE];
        buf[0] = PUSH_CODE_CONTROL_DATA;
        buf[1] = snr_x4(p.snr());
        buf[2] = self.last_rssi as i8 as u8;
        buf[3] = p.path_len;
        buf[4..4 + pl].copy_from_slice(&p.payload[..pl]);
        self.push(&buf[..4 + pl]);
    }

    fn on_raw_data_recv(&mut self, _ctx: &mut MeshCtx<'_>, p: &Packet) {
        let pl = usize::from(p.payload_len).min(p.payload.len());
        if pl + 4 > MAX_FRAME_SIZE {
            return;
        }
        let mut buf = [0u8; MAX_FRAME_SIZE];
        buf[0] = PUSH_CODE_RAW_DATA;
        buf[1] = snr_x4(p.snr());
        buf[2] = self.last_rssi as i8 as u8;
        buf[3] = 0xFF;
        buf[4..4 + pl].copy_from_slice(&p.payload[..pl]);
        self.push(&buf[..4 + pl]);
    }
}

impl ChatHandler for CompanionHandler {
    fn is_auto_add_enabled(&self) -> bool {
        self.prefs.manual_add_contacts & 1 == 0
    }

    fn should_auto_add_contact_type(&self, adv_type: u8) -> bool {
        #[cfg(any(test, feature = "ui-tap"))]
        if let Some(swap) = self.overflow_advert() {
            return swap;
        }
        let wanted = if self.prefs.manual_add_contacts & 1 == 0 {
            true
        } else {
            let bit = match adv_type {
                ADV_TYPE_CHAT => AUTO_ADD_CHAT,
                ADV_TYPE_REPEATER => AUTO_ADD_REPEATER,
                ADV_TYPE_ROOM => AUTO_ADD_ROOM_SERVER,
                ADV_TYPE_SENSOR => AUTO_ADD_SENSOR,
                _ => return false,
            };
            self.prefs.autoadd_config & bit != 0
        };
        if wanted && !self.contacts_room(self.known_contacts) {
            // Not added: the file could no longer be saved. The discovery hook that follows
            // tells the app, as for a full table.
            self.full_pending.set(true);
            return false;
        }
        wanted
    }

    fn on_contacts_full(&mut self, _ctx: &mut ChatCtx<'_, '_>) {
        self.push(&[PUSH_CODE_CONTACTS_FULL]);
    }

    fn should_overwrite_when_full(&self) -> bool {
        // With the overflow on an evicted contact is kept (on the card), so a full table
        // always makes room, whatever the "overwrite oldest" preference says.
        #[cfg(any(test, feature = "ui-tap"))]
        if self.ov_on() {
            return true;
        }
        self.prefs.autoadd_config & AUTO_ADD_OVERWRITE_OLDEST != 0
    }

    fn auto_add_max_hops(&self) -> u8 {
        // A known contact coming back from the overflow is not a new one: no hop limit.
        #[cfg(any(test, feature = "ui-tap"))]
        if self.ov_swap.get().is_some() {
            return 0;
        }
        self.prefs.autoadd_max_hops
    }

    fn on_contact_overwrite(&mut self, ctx: &mut ChatCtx<'_, '_>, pub_key: &[u8; PUB_KEY_SIZE]) {
        // The evicted contact goes to the overflow (the card) instead of being lost.
        #[cfg(any(test, feature = "ui-tap"))]
        if self.ov_on()
            && let Some(i) = ctx.tables().contact_index(pub_key, PUB_KEY_SIZE)
        {
            let r = ctx.contacts()[i].to_record();
            self.ov.insert(r);
        }
        #[cfg(not(any(test, feature = "ui-tap")))]
        let _ = ctx;
        // `deleteBlobByKey` is a stub in ZephCore: the slot is reused by a later advert.
        self.overwrote = true;
        // Its crypto policy goes with it, so the slot is free for another peer.
        #[cfg(feature = "crypto-v2")]
        self.crypto.remove(
            super::crypto_pol::PeerKind::Contact,
            &super::crypto_pol::contact_key(pub_key),
        );
        let mut buf = [0u8; 1 + PUB_KEY_SIZE];
        buf[0] = PUSH_CODE_CONTACT_DELETED;
        buf[1..].copy_from_slice(pub_key);
        self.push(&buf);
    }

    /// `not_added` is the trait's `is_new` argument: true when the advert was heard but the
    /// contact was not added (filtered, too many hops, no room), false for an added or updated one.
    fn on_discovered_contact(
        &mut self,
        ctx: &mut ChatCtx<'_, '_>,
        contact: &ContactInfo,
        not_added: bool,
        path_len: u8,
        path: &[u8],
    ) {
        #[cfg(any(test, feature = "ui-tap"))]
        {
            let swap = self.ov_swap.take();
            self.ov_seen = None;
            if self.ov_replay.take() {
                return;
            }
            if let Some(k) = swap
                && !not_added
                && contact.id.pub_key == k
            {
                self.overflow_swap_in(ctx, &k);
            }
        }
        // The refusal flag belongs to this one advert: taken here whatever the outcome, so it
        // cannot fire for a later one.
        let refused_for_room = self.full_pending.take();
        let now = ctx.mesh().millis();
        if not_added && refused_for_room {
            self.push(&[PUSH_CODE_CONTACTS_FULL]);
        }
        if !not_added {
            // An added contact (the table grew, or a slot was overwritten) is written on the
            // short deadline; a re-advert of a known one on the long one.
            let count = ctx.contacts().len();
            let substantive = count > self.known_contacts || self.overwrote;
            self.known_contacts = count;
            self.overwrote = false;
            self.mark_contacts_dirty(now, substantive);
        }

        if let Some(bl) = path_byte_len(path_len)
            && let Some(src) = path.get(..bl)
        {
            let mut pick = 0;
            let mut oldest = u32::MAX;
            for (i, a) in self.advert_paths.iter().enumerate() {
                if a.pubkey_prefix == contact.id.pub_key[..7] {
                    pick = i;
                    break;
                }
                if a.recv_timestamp < oldest {
                    oldest = a.recv_timestamp;
                    pick = i;
                }
            }
            let ts = ctx.mesh().rtc().now();
            let ap = &mut self.advert_paths[pick];
            ap.pubkey_prefix.copy_from_slice(&contact.id.pub_key[..7]);
            ap.name = contact.name;
            ap.recv_timestamp = ts;
            ap.path[..bl].copy_from_slice(src);
            ap.path_len = path_len;
        }

        if not_added {
            let f = contact_frame(PUSH_CODE_NEW_ADVERT, contact);
            let mut buf = [0u8; ContactFrame::LEN];
            if let Some(n) = f.encode(&mut buf) {
                self.push(&buf[..n]);
            }
        } else {
            let mut buf = [0u8; 1 + PUB_KEY_SIZE];
            buf[0] = PUSH_CODE_ADVERT;
            buf[1..].copy_from_slice(&contact.id.pub_key);
            self.push(&buf);
        }
    }

    fn process_ack(&mut self, ctx: &mut ChatCtx<'_, '_>, data: &[u8; 4]) -> Option<usize> {
        let ack = u32::from_le_bytes(*data);
        if let Some(e) = self.find_and_remove_ack(ack) {
            // Confirmed to the app even if the contact was deleted meanwhile (upstream).
            let now = ctx.mesh().millis();
            // A direct text acknowledged while the route it went over is still stored: that
            // route delivered, and a path return will not replace it (ZephCore 1.19.0). The
            // contact is found by public key, not ZephCore's table index, on purpose: a table
            // compacted while the ACK was pending cannot credit the delivery to another contact.
            if e.direct
                && let Some(c) = ctx
                    .tables()
                    .lookup_contact_by_pub_key(&e.pub_key, PUB_KEY_SIZE)
                && route_fingerprint(&c.out_path, c.out_path_len) == e.route_fp
            {
                self.route_hold.delivered(&e.pub_key, e.route_fp, now);
            }
            let mut buf = [0u8; 9];
            buf[0] = PUSH_CODE_SEND_CONFIRMED;
            buf[1..5].copy_from_slice(data);
            buf[5..9].copy_from_slice(&now.wrapping_sub(e.sent_time).to_le_bytes());
            self.push(&buf);
            #[cfg(any(test, feature = "ui-tap"))]
            self.ui_tap.push_ack(ack, now.wrapping_sub(e.sent_time));
            return ctx.tables().contact_index(&e.pub_key, PUB_KEY_SIZE);
        }
        ctx.check_connections_ack(data)
    }

    fn on_contact_path_updated(&mut self, ctx: &mut ChatCtx<'_, '_>, contact: &ContactInfo) {
        let now = ctx.mesh().millis();
        self.mark_contacts_dirty(now, true);
        let mut buf = [0u8; 1 + PUB_KEY_SIZE];
        buf[0] = PUSH_CODE_PATH_UPDATED;
        buf[1..].copy_from_slice(&contact.id.pub_key);
        self.push(&buf);
    }

    fn on_contact_path_recv(
        &mut self,
        ctx: &mut ChatCtx<'_, '_>,
        from: &ContactInfo,
        in_path: &[u8],
        in_path_len: u8,
        out_path: &[u8],
        out_path_len: u8,
        extra_type: u8,
        extra: &[u8],
    ) -> bool {
        if extra_type == PAYLOAD_TYPE_RESPONSE
            && extra.len() > 4
            && u32::from_le_bytes([extra[0], extra[1], extra[2], extra[3]])
                == self.pending.discovery
        {
            self.pending.discovery = 0;
            if let (Some(ob), Some(ib)) = (path_byte_len(out_path_len), path_byte_len(in_path_len))
                && let (Some(op), Some(ip)) = (out_path.get(..ob), in_path.get(..ib))
            {
                let mut rsp = [0u8; MAX_FRAME_SIZE];
                rsp[0] = PUSH_CODE_PATH_DISCOVERY_RESPONSE;
                rsp[2..8].copy_from_slice(&from.id.pub_key[..6]);
                let mut i = 8;
                rsp[i] = out_path_len;
                i += 1;
                rsp[i..i + ob].copy_from_slice(op);
                i += ob;
                rsp[i] = in_path_len;
                i += 1;
                rsp[i..i + ib].copy_from_slice(ip);
                i += ib;
                self.push(&rsp[..i.min(MAX_FRAME_SIZE)]);
            }
            return false; // no reciprocal path
        }
        // ZephCore 1.19.0: a route that delivered stays when a path return brings another one.
        // What the path return carries is still taken, and the reciprocal path still sent.
        if from.out_path_len != OUT_PATH_UNKNOWN {
            let held = route_fingerprint(&from.out_path, from.out_path_len);
            if self.route_hold.holds(&from.id.pub_key, held)
                && route_fingerprint(out_path, out_path_len) != held
            {
                if extra_type == PAYLOAD_TYPE_ACK {
                    if let Some(ack) = extra.first_chunk::<4>() {
                        self.process_ack(ctx, ack);
                    }
                } else if extra_type == PAYLOAD_TYPE_RESPONSE && !extra.is_empty() {
                    self.on_contact_response(ctx, from, extra);
                }
                return true;
            }
        }
        default_on_contact_path_recv(
            self,
            ctx,
            from,
            in_path,
            in_path_len,
            out_path,
            out_path_len,
            extra_type,
            extra,
        )
    }

    /// ZephCore 1.19.0: the first repeat of a text already received means the contact never
    /// saw our ACK, so the route back lost it: it is no longer held, and this ACK floods.
    fn is_repeated_text(&mut self, from: &ContactInfo, sender_timestamp: u32) -> bool {
        if !self.text_repeats.repeat(&from.id.pub_key, sender_timestamp) {
            return false;
        }
        self.route_hold.release(&from.id.pub_key);
        true
    }

    fn on_message_recv(
        &mut self,
        ctx: &mut ChatCtx<'_, '_>,
        contact: &ContactInfo,
        pkt: &Packet,
        sender_timestamp: u32,
        text: &[u8],
    ) {
        ctx.mark_connection_active(contact);
        self.queue_message(contact, TXT_TYPE_PLAIN, pkt, sender_timestamp, &[], text);
        let now = ctx.mesh().millis();
        self.push_msg_waiting(now);
        let mut prefix = [0u8; 8];
        prefix.copy_from_slice(&contact.id.pub_key[..8]);
        self.note_intact(DmgTarget::Contact(prefix), sender_timestamp, text);
        #[cfg(feature = "crypto-v2")]
        self.crypto_after_text(ctx, contact, sender_timestamp);
    }

    fn on_command_data_recv(
        &mut self,
        ctx: &mut ChatCtx<'_, '_>,
        contact: &ContactInfo,
        pkt: &Packet,
        sender_timestamp: u32,
        text: &[u8],
    ) {
        ctx.mark_connection_active(contact);
        // A find-me reply is recorded for `get find.last`; the app still gets the message.
        let back = self.rx_info(contact, pkt);
        let now = ctx.mesh().millis();
        self.find.on_cli_data(now, &contact.id.pub_key, text, back);
        self.queue_message(contact, TXT_TYPE_CLI_DATA, pkt, sender_timestamp, &[], text);
        self.push_msg_waiting(now);
    }

    fn on_cli_command_recv(
        &mut self,
        ctx: &mut ChatCtx<'_, '_>,
        contact: &ContactInfo,
        pkt: &Packet,
        sender_timestamp: u32,
        text: &[u8],
        _reply: &mut Vec<u8, MAX_TEXT_LEN>,
    ) {
        ctx.mark_connection_active(contact);
        let remote_cli = contact.is_remote_cli_allowed();
        // A contact on the find allow list (and without the remote-CLI flag) may run `find me`
        // and nothing else; any other line from it goes to the app as from anyone.
        let find_only = !remote_cli
            && self.find.is_allowed(&contact.id.pub_key)
            && matches!(parse_find_me(split_tag(cli_line(text)).1), Some(Ok(_)));
        if remote_cli || find_only {
            // Timestamp 0 would run as a local command; an old one is a replay. Both are dropped.
            if !self.cli_ts_fresh(&contact.id.pub_key, sender_timestamp) {
                return;
            }
            // Run after the poll, where the CLI can reach the board and the radio; the reply is
            // sent from there.
            let mut t: Vec<u8, MAX_TEXT_LEN> = Vec::new();
            let n = text.len().min(MAX_TEXT_LEN);
            let _ = t.extend_from_slice(&text[..n]);
            let _ = self.cli_queue.push_back(RemoteCli {
                pub_key: contact.id.pub_key,
                sender_ts: sender_timestamp,
                text: t,
                rx: self.rx_info(contact, pkt),
                find_only,
            });
        } else {
            self.queue_message(
                contact,
                TXT_TYPE_CLI_COMMAND,
                pkt,
                sender_timestamp,
                &[],
                text,
            );
            let now = ctx.mesh().millis();
            self.push_msg_waiting(now);
        }
    }

    fn on_signed_message_recv(
        &mut self,
        ctx: &mut ChatCtx<'_, '_>,
        contact: &ContactInfo,
        pkt: &Packet,
        sender_timestamp: u32,
        sender_prefix: &[u8; 4],
        text: &[u8],
    ) {
        ctx.mark_connection_active(contact);
        let now = ctx.mesh().millis();
        self.mark_contacts_dirty(now, true);
        self.queue_message(
            contact,
            TXT_TYPE_SIGNED_PLAIN,
            pkt,
            sender_timestamp,
            sender_prefix,
            text,
        );
        self.push_msg_waiting(now);
        #[cfg(feature = "crypto-v2")]
        self.crypto_after_text(ctx, contact, sender_timestamp);
    }

    fn calc_flood_timeout_millis_for(&self, pkt_airtime_millis: u32) -> u32 {
        500 + (24.0f32 * pkt_airtime_millis as f32) as u32
    }

    fn calc_direct_timeout_millis_for(&self, pkt_airtime_millis: u32, path_len: u8) -> u32 {
        let hops = f32::from((path_len & 63) + 1);
        500 + ((pkt_airtime_millis as f32 * 6.0 + 250.0) * hops) as u32
    }

    fn on_send_timeout(&mut self, _ctx: &mut ChatCtx<'_, '_>) {}

    fn on_channel_message_recv(
        &mut self,
        ctx: &mut ChatCtx<'_, '_>,
        channel: &GroupChannel,
        pkt: &Packet,
        timestamp: u32,
        text: &[u8],
    ) {
        let idx = ctx
            .tables()
            .find_channel_idx(channel)
            .map_or(0xFF, |i| i as u8);
        let msg = ChannelMsg {
            v3: self.app_target_ver >= 3,
            snr_x4: snr_x4(pkt.snr()) as i8,
            channel_idx: idx,
            path_len: if pkt.is_route_flood() {
                pkt.path_len
            } else {
                OUT_PATH_UNKNOWN
            },
            txt_type: TXT_TYPE_PLAIN,
            timestamp,
            text,
        };
        let mut frame = [0u8; MAX_FRAME_SIZE];
        if let Some(n) = msg.encode(&mut frame) {
            self.offline.push(&frame[..n], self.sync_pending);
        }
        let now = ctx.mesh().millis();
        self.push_msg_waiting(now);
        if idx != 0xFF {
            self.note_intact(DmgTarget::Channel(idx), timestamp, text);
        }
        #[cfg(any(test, feature = "ui-tap"))]
        if idx != 0xFF {
            self.ui_tap.push_msg(
                crate::ui_tap::TapFrom::Channel(idx),
                msg.txt_type,
                timestamp,
                msg.path_len,
                msg.snr_x4,
                text,
            );
            self.ui_tap
                .note_rx(Self::tap_path(pkt), self.last_rssi as i16);
        }
    }

    fn on_channel_data_recv(
        &mut self,
        ctx: &mut ChatCtx<'_, '_>,
        channel: &GroupChannel,
        pkt: &Packet,
        data_type: u16,
        data: &[u8],
    ) {
        if data.len() > MAX_CHANNEL_DATA_LENGTH {
            return;
        }
        let idx = ctx
            .tables()
            .find_channel_idx(channel)
            .map_or(0xFF, |i| i as u8);
        let msg = ChannelDataRecv {
            snr_x4: snr_x4(pkt.snr()) as i8,
            channel_idx: idx,
            path_len: if pkt.is_route_flood() {
                pkt.path_len
            } else {
                OUT_PATH_UNKNOWN
            },
            data_type,
            data,
        };
        let mut frame = [0u8; MAX_FRAME_SIZE];
        if let Some(n) = msg.encode(&mut frame) {
            self.offline.push(&frame[..n], self.sync_pending);
        }
        let now = ctx.mesh().millis();
        self.push_msg_waiting(now);
    }

    fn on_contact_request(
        &mut self,
        _ctx: &mut ChatCtx<'_, '_>,
        contact: &ContactInfo,
        sender_timestamp: u32,
        data: &[u8],
        reply: &mut [u8],
    ) -> usize {
        if data.first() != Some(&REQ_TYPE_GET_TELEMETRY_DATA) || reply.len() < 4 {
            return 0;
        }
        let cp = contact.flags >> 1; // LSB is the favourite bit
        let p = &self.prefs;
        let mut perms = match p.telemetry_mode_base {
            TELEM_MODE_ALLOW_ALL => TELEM_PERM_BASE,
            TELEM_MODE_ALLOW_FLAGS => cp & TELEM_PERM_BASE,
            _ => 0,
        };
        perms |= match p.telemetry_mode_loc {
            TELEM_MODE_ALLOW_ALL => TELEM_PERM_LOCATION,
            TELEM_MODE_ALLOW_FLAGS => cp & TELEM_PERM_LOCATION,
            _ => 0,
        };
        perms |= match p.telemetry_mode_env {
            TELEM_MODE_ALLOW_ALL => TELEM_PERM_ENVIRONMENT,
            TELEM_MODE_ALLOW_FLAGS => cp & TELEM_PERM_ENVIRONMENT,
            _ => 0,
        };
        if let Some(&mask) = data.get(1) {
            perms &= !mask; // the first reserved byte is an inverse mask
        }
        if perms & TELEM_PERM_BASE == 0 {
            return 0;
        }
        reply[..4].copy_from_slice(&sender_timestamp.to_le_bytes());
        4 + self.self_telemetry(perms, &mut reply[4..])
    }

    fn on_contact_response(
        &mut self,
        ctx: &mut ChatCtx<'_, '_>,
        contact: &ContactInfo,
        data: &[u8],
    ) {
        let len = data.len().min(usize::from(u8::MAX)); // upstream's length is a uint8_t
        let data = &data[..len];
        if len < 4 {
            return;
        }
        let tag = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let key_prefix = u32::from_le_bytes([
            contact.id.pub_key[0],
            contact.id.pub_key[1],
            contact.id.pub_key[2],
            contact.id.pub_key[3],
        ]);
        let prefix6 = &contact.id.pub_key[..6];

        if self.pending.login != 0 && self.pending.login == key_prefix {
            self.pending.login = 0;
            let mut rsp = [0u8; 16];
            let n = if len > 4 && data[4..].starts_with(b"OK") {
                rsp[0] = PUSH_CODE_LOGIN_SUCCESS;
                rsp[1] = 0; // legacy: not admin
                rsp[2..8].copy_from_slice(prefix6);
                8
            } else if len > 4 && data[4] == RESP_SERVER_LOGIN_OK {
                if len > 5 {
                    let keep_alive_secs = u16::from(data[5]) * 16;
                    if keep_alive_secs > 0 {
                        ctx.start_connection(contact, keep_alive_secs);
                    }
                }
                rsp[0] = PUSH_CODE_LOGIN_SUCCESS;
                rsp[1] = if len > 6 { data[6] } else { 0 };
                rsp[2..8].copy_from_slice(prefix6);
                rsp[8..12].copy_from_slice(&tag.to_le_bytes());
                rsp[12] = if len > 7 { data[7] } else { 0 };
                rsp[13] = if len > 12 { data[12] } else { 0 };
                14
            } else {
                rsp[0] = PUSH_CODE_LOGIN_FAIL;
                rsp[2..8].copy_from_slice(prefix6);
                8
            };
            self.push(&rsp[..n]);
            return;
        }

        if self.pending.status != 0 && len > 4 && self.pending.status == key_prefix {
            self.pending.status = 0;
            self.push_prefixed(PUSH_CODE_STATUS_RESPONSE, prefix6, &data[4..], 128);
            return;
        }

        if len > 4 && tag == self.pending.telemetry {
            self.pending.telemetry = 0;
            self.push_prefixed(PUSH_CODE_TELEMETRY_RESPONSE, prefix6, &data[4..], 128);
            return;
        }

        if len > 4 && tag == self.pending.req {
            self.pending.req = 0;
            self.push_prefixed(
                PUSH_CODE_BINARY_RESPONSE,
                &tag.to_le_bytes(),
                &data[4..],
                MAX_FRAME_SIZE,
            );
            return;
        }

        // An unmatched response (e.g. pushed telemetry): tag and payload as they are.
        self.push_prefixed(PUSH_CODE_BINARY_RESPONSE, &[], data, MAX_FRAME_SIZE);
    }

    fn send_flood_scoped_contact(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        _recipient: &ContactInfo,
        pkt: PacketHandle,
        delay_ms: u32,
    ) {
        self.send_flood_scoped_default(ctx, pkt, delay_ms);
    }

    fn send_flood_scoped_channel(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        _channel: &GroupChannel,
        pkt: PacketHandle,
        delay_ms: u32,
    ) {
        self.send_flood_scoped_default(ctx, pkt, delay_ms);
    }

    /// Serves the advert the driver read for the pending share/export (`getBlobByKey`); the
    /// flash is never read from a mesh hook.
    fn get_blob_by_key(&mut self, key: &[u8], dest: &mut [u8]) -> usize {
        self.blob_io.serve(key, dest)
    }

    /// Queues the advert for the next [`SaveMask::BLOBS`](crate::effects::SaveMask::BLOBS) save
    /// (`putBlobByKey`), stamped now. The file is written later, in a batch.
    fn put_blob_by_key(&mut self, key: &[u8], src: &[u8]) -> bool {
        let (secs, ms) = (self.now_secs, self.now_ms);
        self.blobs.push(key, src, secs, ms)
    }

    /// Sends a contact the envelope its policy names (`legacy`: V1).
    #[cfg(feature = "crypto-v2")]
    fn contact_envelope(&self, contact: &ContactInfo) -> meshcore::envelope::Envelope {
        self.contact_policy(contact).send_envelope()
    }

    /// Sends a channel the envelope its policy names (`legacy`: V1).
    #[cfg(feature = "crypto-v2")]
    fn channel_envelope(&self, channel: &GroupChannel) -> meshcore::envelope::Envelope {
        self.channel_policy(channel).send_envelope()
    }

    /// Accepts what the peer's policy accepts (`v2only` refuses V1). An anonymous request is
    /// accepted only as V1, as before (no policy applies to it). A contact is never upgraded
    /// here: a verified v2 payload from a legacy contact only marks it pending, and the upgrade
    /// waits for the message's freshness check (see `crypto_after_text`).
    #[cfg(feature = "crypto-v2")]
    fn accept_envelope(
        &mut self,
        from: meshcore::chat::ChatPeer<'_>,
        env: meshcore::envelope::Envelope,
    ) -> bool {
        use meshcore::chat::ChatPeer;
        // Any payload that opens replaces the mark of an earlier one.
        self.v2_pending = None;
        match from {
            ChatPeer::Contact(c) => {
                let policy = self.contact_policy(c);
                if !policy.accepts(env) {
                    return false;
                }
                // Only a chat contact is ever upgraded (see `contact_policy`).
                if c.adv_type == ADV_TYPE_CHAT && policy.upgraded(env).is_some() {
                    self.v2_pending = Some(super::crypto_pol::contact_key(&c.id.pub_key));
                }
                true
            }
            // Channels accept v2 but are never upgraded automatically.
            ChatPeer::Channel(ch) => self.channel_policy(ch).accepts(env),
            ChatPeer::Anon(_) => env == meshcore::envelope::Envelope::V1,
        }
    }

    fn on_advert_time_sample(&mut self, id: &Identity, timestamp: u32, hops: u8) {
        #[cfg(any(test, feature = "ui-tap"))]
        if self.ov_on() {
            self.ov_seen = Some((id.pub_key, timestamp));
        }
        let now = self.now_ms;
        self.timesync.note_advert(&id.pub_key, timestamp, hops, now);
    }
}

/// A CLI line as text: up to the first NUL, and the longest valid UTF-8 prefix of that.
pub(crate) fn cli_line(b: &[u8]) -> &str {
    crate::cli::util::utf8_prefix(crate::cli::util::c_str(b))
}

/// `serializeContact` as a frame with `code`.
pub(crate) fn contact_frame(code: u8, c: &ContactInfo) -> ContactFrame {
    ContactFrame {
        code,
        pub_key: c.id.pub_key,
        adv_type: c.adv_type,
        flags: c.flags,
        out_path_len: c.out_path_len,
        out_path: c.out_path,
        name: strzcpy::<32>(&c.name),
        last_advert_timestamp: c.last_advert_timestamp,
        gps_lat: c.gps_lat,
        gps_lon: c.gps_lon,
        lastmod: c.lastmod,
    }
}
