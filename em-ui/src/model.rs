//! The UI <-> node contract: plain data types and the [`UiNode`] trait the UI drives.

/// Longest stored name, in bytes.
pub const NAME_MAX: usize = 32;
/// Longest node name, in bytes: the node keeps it in a 32-byte field with a closing NUL (the CLI's
/// `set name` cuts a longer one).
pub const NODE_NAME_MAX: usize = NAME_MAX - 1;
/// Longest message text, in bytes (MeshCore `MAX_TEXT_LEN`).
pub const TEXT_MAX: usize = 160;
/// A contact, channel or node name.
pub type Name = heapless::String<NAME_MAX>;

/// A conversation: a direct chat with a contact or a channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ConvId {
    /// Direct chat, by public key prefix.
    Dm([u8; 6]),
    /// Channel, by channel index.
    Channel(u8),
}

/// A message handle, unique within the node's history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MsgId(pub u32);

/// Delivery state of an own message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Queued, not yet on air.
    Sending,
    /// Transmitted.
    Sent,
    /// Heard repeated by a neighbour (not produced in the prototype).
    Repeated,
    /// The recipient acknowledged.
    Acked,
    /// No acknowledgement in time, or refused.
    Failed,
}

/// How a message travelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// Direct.
    Direct,
    /// Flooded through `hops` repeaters.
    Flood {
        /// Hop count.
        hops: u8,
    },
    /// Not known.
    Unknown,
}

/// Kind of a contact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactKind {
    /// A chat companion.
    Companion,
    /// A repeater.
    Repeater,
    /// A room server.
    Room,
    /// A sensor.
    Sensor,
    /// Not known.
    Unknown,
}

/// Kind of a channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelKind {
    /// The public channel.
    Public,
    /// A hashtag channel.
    Hashtag,
    /// A private (keyed) channel.
    Private,
}

/// Known path to a contact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathInfo {
    /// Direct.
    Direct,
    /// Through this many repeaters.
    Hops(u8),
    /// No path known.
    Unknown,
}

/// Kind of a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConvKind {
    /// Direct chat with a contact of this kind.
    Dm(ContactKind),
    /// Channel of this kind.
    Channel(ChannelKind),
}

/// One message in a conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    /// Handle.
    pub id: MsgId,
    /// Conversation it belongs to.
    pub conv: ConvId,
    /// True for messages this node sent.
    pub outgoing: bool,
    /// Channel: the parsed "name: " prefix; DM: the contact name; own: empty.
    pub sender: Name,
    /// Unix seconds: the sender's timestamp (received) or ours (sent).
    pub time: u32,
    /// The text.
    pub text: heapless::String<TEXT_MAX>,
    /// `Some` exactly for outgoing messages.
    pub delivery: Option<Delivery>,
    /// How it travelled.
    pub route: Route,
    /// Receive SNR in quarter dB.
    pub snr_x4: Option<i8>,
    /// Outgoing DM with no path: it went out as a flood.
    pub sent_as_flood: bool,
}

/// A row of the conversation list.
#[derive(Clone, Debug, PartialEq)]
pub struct ConvSummary {
    /// Conversation id.
    pub id: ConvId,
    /// Kind.
    pub kind: ConvKind,
    /// Display name.
    pub name: Name,
    /// Time of the last message, unix seconds.
    pub last_time: u32,
    /// Start of the last message text.
    pub preview: heapless::String<48>,
    /// Who sent the last message (channels).
    pub preview_sender: Name,
    /// The last message is ours.
    pub preview_from_me: bool,
    /// Unread messages.
    pub unread: u16,
}

/// A row of the contact list.
#[derive(Clone, Debug, PartialEq)]
pub struct ContactSummary {
    /// Public key prefix used as the DM id.
    pub prefix: [u8; 6],
    /// Longer key prefix for display.
    pub key_prefix8: [u8; 8],
    /// Name.
    pub name: Name,
    /// Kind.
    pub kind: ContactKind,
    /// Seconds since last heard.
    pub last_heard_age_s: Option<u32>,
    /// Path.
    pub path: PathInfo,
    /// A chat can be opened with this contact.
    pub can_chat: bool,
}

/// A row of the channel list.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelSummary {
    /// Channel index.
    pub idx: u8,
    /// Name.
    pub name: Name,
    /// Kind.
    pub kind: ChannelKind,
    /// Unread messages.
    pub unread: u16,
    /// Time of the last message.
    pub last_time: Option<u32>,
}

/// State of the radio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioState {
    /// Still starting.
    Starting,
    /// Running.
    Ok,
    /// Transmit gate closed.
    TxOff,
    /// Failed.
    Fault,
}

/// Radio settings and state.
#[derive(Clone, Debug, PartialEq)]
pub struct RadioInfo {
    /// State.
    pub state: RadioState,
    /// Frequency in kHz.
    pub freq_khz: u32,
    /// Bandwidth in Hz.
    pub bw_hz: u32,
    /// Spreading factor.
    pub sf: u8,
    /// Coding rate denominator offset as MeshCore stores it (5..=8).
    pub cr: u8,
    /// Transmit power in dBm.
    pub tx_dbm: i8,
    /// Preset name, if the settings match one.
    pub preset: Option<Name>,
}

/// Battery reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    /// Millivolts.
    pub mv: u16,
    /// Charge, 0..=100.
    pub percent: u8,
    /// Charging, when known.
    pub charging: Option<bool>,
}

/// The GPS receiver, on a node that has one.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct GpsStatus {
    /// The receiver answered (false: no sentences came when it was switched on).
    pub found: bool,
    /// Switched on (searching, or asleep between fixes of its duty cycle).
    pub on: bool,
    /// The last solution was a satellite fix.
    pub fix: bool,
    /// Satellites used in the last solution.
    pub sats: u8,
    /// The last known position, micro-degrees (latitude, longitude); `None` before the first fix.
    pub position_e6: Option<(i32, i32)>,
    /// Altitude of the last fix, metres.
    pub alt_m: Option<i32>,
}

// The position must not reach logs through `{:?}` (of this, or of a `NodeStatus` or the
// platform facts that carry it), so Debug only says whether one is known.
impl core::fmt::Debug for GpsStatus {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let set = |known: bool| if known { "<set>" } else { "<none>" };
        f.debug_struct("GpsStatus")
            .field("found", &self.found)
            .field("on", &self.on)
            .field("fix", &self.fix)
            .field("sats", &self.sats)
            .field(
                "position",
                &format_args!("{}", set(self.position_e6.is_some())),
            )
            .field("alt", &format_args!("{}", set(self.alt_m.is_some())))
            .finish()
    }
}

/// Bluetooth state.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BleInfo {
    /// Bluetooth is on.
    pub enabled: bool,
    /// A phone is connected.
    pub connected: bool,
    /// A phone is bonded, when known.
    pub bonded: Option<bool>,
    /// Pairing PIN.
    pub pin: Option<u32>,
}

// The PIN must not reach logs through `{:?}`, so Debug only says whether one is set.
impl core::fmt::Debug for BleInfo {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BleInfo")
            .field("enabled", &self.enabled)
            .field("connected", &self.connected)
            .field("bonded", &self.bonded)
            .field(
                "pin",
                &format_args!("{}", if self.pin.is_some() { "<set>" } else { "None" }),
            )
            .finish()
    }
}

/// The node most recently heard.
#[derive(Clone, Debug, PartialEq)]
pub struct Heard {
    /// Its name.
    pub name: Name,
    /// Seconds ago.
    pub age_s: u32,
    /// SNR in quarter dB.
    pub snr_x4: Option<i8>,
}

/// Node-wide status.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeStatus {
    /// Node name.
    pub name: Name,
    /// Public key.
    pub pub_key: [u8; 32],
    /// Firmware version.
    pub firmware: &'static str,
    /// Build id.
    pub build: &'static str,
    /// Seconds since boot.
    pub uptime_s: u32,
    /// Wall clock, unix seconds; `None` when not set.
    pub clock: Option<u32>,
    /// Battery.
    pub battery: Option<Battery>,
    /// The GPS receiver; `None` on a node without one.
    pub gps: Option<GpsStatus>,
    /// Radio.
    pub radio: RadioInfo,
    /// Last node heard.
    pub last_heard: Option<Heard>,
    /// Bluetooth.
    pub ble: BleInfo,
    /// Contacts known.
    pub contacts_known: u16,
    /// Unread messages in all conversations.
    pub unread_total: u16,
}

/// Change counters the UI polls to learn what to re-read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Revisions {
    /// [`UiNode::status`].
    pub status: u32,
    /// [`UiNode::for_each_conversation`].
    pub convs: u32,
    /// [`UiNode::for_each_contact`].
    pub contacts: u32,
    /// [`UiNode::for_each_channel`].
    pub channels: u32,
    /// [`UiNode::messages`].
    pub messages: u32,
    /// [`UiNode::storage`] and [`UiNode::take_backup_passphrase`].
    pub storage: u32,
    /// [`UiNode::for_each_packet`]. A node without a packet log leaves it at 0.
    pub packets: u32,
}

/// Why a send or an advert did not go out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// Unknown contact, channel or message.
    NotFound,
    /// Nothing to send.
    Empty,
    /// Over the length limit.
    TooLong,
    /// A node table is full.
    TableFull,
    /// The transmit gate is closed.
    TxOff,
    /// The node is busy, try again.
    Busy,
}

/// Kind of advert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdvertKind {
    /// Neighbours only.
    ZeroHop,
    /// Flooded through repeaters.
    Flood,
}

/// Something the node tells the UI between polls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeEvent {
    /// A message arrived.
    NewMessage {
        /// Conversation.
        conv: ConvId,
        /// Message.
        id: MsgId,
    },
    /// An own message changed delivery state.
    Delivery {
        /// Message.
        id: MsgId,
        /// New state.
        state: Delivery,
    },
    /// An advert finished.
    AdvertDone(Result<(), SendError>),
    /// Bluetooth state changed.
    BleChanged,
    /// The storage state changed, or a backup passphrase is ready to be taken.
    Storage,
    /// The node finished a [`SettingsCommand`]: what came of it.
    Settings(Result<SettingsOutcome, SettingsError>),
}

/// Radio settings: one of the presets the UI offers ([`crate::presets`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RadioParams {
    /// Frequency in kHz.
    pub freq_khz: u32,
    /// Bandwidth in Hz.
    pub bw_hz: u32,
    /// Spreading factor.
    pub sf: u8,
    /// Coding rate denominator (5..=8).
    pub cr: u8,
}

/// A settings change the user confirmed on the device. The node applies it exactly as its CLI
/// would (`set name`, `set radio`, `set tx`, `reboot`): same checks, same saving, same restart
/// rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsCommand {
    /// A new node name.
    SetName(Name),
    /// A new radio preset (applies after a restart).
    SetRadio(RadioParams),
    /// A new transmit power in dBm (applies after a restart).
    SetTxPower(i8),
    /// Restart the node now.
    Restart,
}

/// What a [`SettingsCommand`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsOutcome {
    /// Saved and in effect.
    Saved,
    /// Saved; takes effect after a restart.
    RestartNeeded,
    /// The node is restarting.
    Restarting,
}

/// Why a [`SettingsCommand`] was not done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsError {
    /// Another change is still being applied; try again.
    Busy,
    /// This node cannot change settings from the screen.
    Unavailable,
    /// The node refused the value (its CLI said no).
    Refused,
}

/// What the device may offer for editing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsLimits {
    /// Lowest transmit power, dBm.
    pub tx_min_dbm: i8,
    /// Highest transmit power the board allows, dBm.
    pub tx_max_dbm: i8,
}

/// Payload type of a received packet, as the Radio packet log names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketKind {
    /// A request (`REQ`).
    Request,
    /// A response (`RESPONSE`).
    Response,
    /// A direct text message (`TXT_MSG`).
    Text,
    /// An acknowledgement (`ACK`).
    Ack,
    /// A node advert (`ADVERT`).
    Advert,
    /// A channel text message (`GRP_TXT`).
    GroupText,
    /// Channel data (`GRP_DATA`).
    GroupData,
    /// An anonymous request (`ANON_REQ`).
    AnonRequest,
    /// A returned path (`PATH`).
    Path,
    /// A trace (`TRACE`).
    Trace,
    /// Several packets in one (`MULTIPART`).
    Multipart,
    /// A control packet (`CONTROL`).
    Control,
    /// Raw custom data (`RAW_CUSTOM`).
    RawCustom,
    /// Any other payload type, with its number.
    Other(u8),
}

impl PacketKind {
    /// The MeshCore payload type number (the `PAYLOAD_TYPE_*` value) as a kind.
    pub fn from_payload_type(t: u8) -> Self {
        match t {
            0x00 => PacketKind::Request,
            0x01 => PacketKind::Response,
            0x02 => PacketKind::Text,
            0x03 => PacketKind::Ack,
            0x04 => PacketKind::Advert,
            0x05 => PacketKind::GroupText,
            0x06 => PacketKind::GroupData,
            0x07 => PacketKind::AnonRequest,
            0x08 => PacketKind::Path,
            0x09 => PacketKind::Trace,
            0x0A => PacketKind::Multipart,
            0x0B => PacketKind::Control,
            0x0F => PacketKind::RawCustom,
            t => PacketKind::Other(t),
        }
    }
}

/// One received packet in the Radio packet log.
#[derive(Clone, Debug, PartialEq)]
pub struct PacketInfo {
    /// When it was received: unix seconds, or `None` while the node has no clock.
    pub time: Option<u32>,
    /// Payload type.
    pub kind: PacketKind,
    /// Who sent it, when the node can tell (a contact name, or a hex key prefix); empty otherwise.
    pub from: Name,
    /// Hops it travelled (the path length); 0 for a direct packet.
    pub hops: u8,
    /// Receive SNR in quarter dB.
    pub snr_x4: Option<i8>,
    /// Receive RSSI in dBm.
    pub rssi_dbm: Option<i16>,
}

/// Why a card cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotReadable {
    /// The card is not FAT32.
    NotFat,
    /// The card did not answer or reported errors.
    CardError,
    /// The EmberMesh folder on the card is damaged.
    HeaderDamaged,
    /// The card holds older data than this node last saw; the user decides whether to go on.
    RolledBack,
}

/// What the storage task is busy with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageJob {
    /// Opening the card.
    Opening,
    /// Writing a backup.
    Backup,
    /// Deleting the folders of other identities.
    DeleteOld,
}

/// State of the card store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StorageState {
    /// No card in the slot.
    #[default]
    NoCard,
    /// A card was found and is being read.
    Starting,
    /// The card has no folder for this node: the user is asked once whether to use it.
    NeedsConsent,
    /// In use.
    Ready,
    /// The card stopped answering; the node keeps retrying.
    Lost,
    /// The card cannot be used.
    NotReadable(NotReadable),
    /// A long job is running.
    Working {
        /// The job.
        what: StorageJob,
        /// Progress, 0..=100.
        pct: u8,
    },
}

/// What the UI shows about the card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageStatus {
    /// State.
    pub state: StorageState,
    /// Card size in MB (meaningful while the card is in use).
    pub total_mb: u32,
    /// Free space in MB.
    pub free_mb: u32,
    /// Messages stored on the card.
    pub messages: u32,
    /// Unix seconds of the newest backup.
    pub last_backup: Option<u32>,
    /// Backups on the card; a change after a job means it wrote one.
    pub backups: u16,
    /// The card is 80% full or more.
    pub warn: bool,
    /// Folders of other identities on the card (unreadable with this node's key).
    pub other_ids: u8,
    /// "Keep extra contacts on the card" is on (a setting of the node, off by default). It takes
    /// effect at once, with no restart. The bridge reports it; the storage task does not.
    pub overflow: bool,
    /// Some stored data is damaged (the node skipped it).
    pub damaged: bool,
    /// The card's index was rebuilt; with `RolledBack` the card may be older than expected.
    pub rebuilt: bool,
}

/// A request from the UI to the storage task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageCommand {
    /// Create this node's folder on the card and start using it.
    UseCard,
    /// Go on although the card is older than expected.
    AcceptRollback,
    /// Write a backup. The passphrase comes back through [`UiNode::take_backup_passphrase`].
    Backup {
        /// Also store the node's private key.
        include_identity: bool,
    },
    /// Delete the backup whose passphrase the user did not save (cancels it if still running).
    DeleteBackup,
    /// Delete the folders of other identities.
    DeleteOtherIds,
    /// Turn "Keep extra contacts on the card" on or off. The node applies it (the storage task
    /// never sees this command); it is accepted in every card state.
    SetOverflow(bool),
}

/// Why a storage command was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageError {
    /// A job is running; try again.
    Busy,
    /// No storage, or not in a state that takes this command.
    Unavailable,
}

/// Longest passphrase, in bytes: 8 words of at most 8 letters and 7 dashes use 71.
pub const PASSPHRASE_MAX: usize = 96;

/// A backup passphrase: lowercase words joined with `-`, in a fixed buffer that is wiped on drop.
///
/// Not `Clone` and not `PartialEq`, so copies are not made by accident; `Debug` prints nothing
/// of the contents.
pub struct Passphrase {
    buf: zeroize::Zeroizing<[u8; PASSPHRASE_MAX]>,
    len: u8,
}

impl Passphrase {
    /// An empty passphrase.
    pub fn new() -> Self {
        Passphrase {
            buf: zeroize::Zeroizing::new([0; PASSPHRASE_MAX]),
            len: 0,
        }
    }

    /// Replaces the contents. Returns false (and leaves it empty) when `s` is longer than
    /// [`PASSPHRASE_MAX`].
    pub fn set(&mut self, s: &[u8]) -> bool {
        self.clear();
        if s.len() > PASSPHRASE_MAX {
            return false;
        }
        self.buf[..s.len()].copy_from_slice(s);
        self.len = s.len() as u8;
        true
    }

    /// Wipes the contents.
    pub fn clear(&mut self) {
        zeroize::Zeroize::zeroize(&mut *self.buf);
        self.len = 0;
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// True when empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len as usize]
    }

    /// Word `i` (0 based) of the `-` separated passphrase.
    pub fn word(&self, i: usize) -> Option<&[u8]> {
        self.as_bytes().split(|&b| b == b'-').nth(i)
    }

    /// Test hook: every byte of the buffer is zero.
    #[cfg(test)]
    pub(crate) fn is_wiped(&self) -> bool {
        self.len == 0 && self.buf.iter().all(|&b| b == 0)
    }
}

impl Default for Passphrase {
    fn default() -> Self {
        Self::new()
    }
}

// The words must not reach logs through `{:?}`.
impl core::fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Passphrase")
            .field("len", &self.len)
            .field("words", &format_args!("<redacted>"))
            .finish()
    }
}

/// What the UI needs from the node.
///
/// Read methods copy out under a short lock: closures must be quick and must not block.
pub trait UiNode {
    /// Change counters.
    fn revisions(&self) -> Revisions;
    /// Node status.
    fn status(&self) -> NodeStatus;
    /// Conversations, newest first.
    fn for_each_conversation(&self, f: &mut dyn FnMut(&ConvSummary));
    /// Contacts, last heard first.
    fn for_each_contact(&self, f: &mut dyn FnMut(&ContactSummary));
    /// Channels, by index.
    fn for_each_channel(&self, f: &mut dyn FnMut(&ChannelSummary));
    /// Up to `max` messages before `before` (or the newest), handed to `f` oldest first.
    /// Returns how many were handed over.
    fn messages(
        &self,
        conv: ConvId,
        before: Option<MsgId>,
        max: usize,
        f: &mut dyn FnMut(&Message),
    ) -> usize;
    /// One message by id.
    fn message(&self, id: MsgId) -> Option<Message>;
    /// Most text bytes a message to `conv` may hold: DM 160; channel 160 - (own name + 2).
    fn max_text_bytes(&self, conv: ConvId) -> usize;
    /// Next pending event, if any.
    fn take_event(&mut self) -> Option<NodeEvent>;
    /// Queues the send; the message appears at once as Sending.
    fn send_text(&mut self, conv: ConvId, text: &str) -> Result<MsgId, SendError>;
    /// Retries an own Failed DM: same timestamp, attempt + 1.
    fn retry(&mut self, id: MsgId) -> Result<(), SendError>;
    /// Marks a conversation read.
    fn mark_read(&mut self, conv: ConvId);
    /// Sends an advert; the result arrives as [`NodeEvent::AdvertDone`].
    fn send_advert(&mut self, kind: AdvertKind);
    /// State of the microSD card store. The default is "no card", so a node without storage
    /// needs no code.
    fn storage(&self) -> StorageStatus {
        StorageStatus::default()
    }
    /// Asks the storage task to do something; progress arrives through [`UiNode::storage`].
    /// The default refuses every command.
    fn storage_command(&mut self, _cmd: StorageCommand) -> Result<(), StorageError> {
        Err(StorageError::Unavailable)
    }
    /// One-shot: moves the passphrase of the backup being written into `out` and forgets its own
    /// copy. Returns false when none is waiting. The default has none.
    fn take_backup_passphrase(&mut self, _out: &mut Passphrase) -> bool {
        false
    }
    /// Recently received packets, newest first, for the Radio packet log. The UI reads them again
    /// when [`Revisions::packets`] moves and keeps at most the first `max`; the node may stop
    /// early. The default has none, so a node without a packet log needs no code.
    fn for_each_packet(&self, _max: usize, _f: &mut dyn FnMut(&PacketInfo)) {}
    /// Whether the name, the radio preset and the TX power can be changed from the screen, and
    /// the TX power range. The default (`None`) keeps the Settings pages read-only.
    fn settings_limits(&self) -> Option<SettingsLimits> {
        None
    }
    /// Queues a settings change; the result arrives as [`NodeEvent::Settings`]. The default
    /// refuses every change.
    fn settings_command(&mut self, _cmd: &SettingsCommand) -> Result<(), SettingsError> {
        Err(SettingsError::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    #[test]
    fn debug_never_prints_the_pin() {
        let b = BleInfo {
            enabled: true,
            connected: false,
            bonded: None,
            pin: Some(123_456),
        };
        let s = format!("{b:?}");
        assert!(s.contains("<set>") && !s.contains("123456"), "{s}");
        let b = BleInfo { pin: None, ..b };
        assert!(format!("{b:?}").contains("pin: None"));
    }

    #[test]
    fn debug_never_prints_the_position() {
        let g = GpsStatus {
            found: true,
            on: true,
            fix: true,
            sats: 9,
            position_e6: Some((-33_854_667, 151_209_300)),
            alt_m: Some(-1_234),
        };
        let s = format!("{g:?}");
        assert_eq!(
            s,
            "GpsStatus { found: true, on: true, fix: true, sats: 9, position: <set>, alt: <set> }"
        );
        for digits in ["33854667", "33", "151209300", "151", "1234"] {
            assert!(!s.contains(digits), "{s}");
        }
        // Pretty-printed too.
        let p = format!("{g:#?}");
        assert!(p.contains("position: <set>") && !p.contains("151"), "{p}");
        let none = format!("{:?}", GpsStatus::default());
        assert!(
            none.contains("position: <none>") && none.contains("alt: <none>"),
            "{none}"
        );
        // A status that carries it (as the UI and the platform facts do) prints no position.
        let n = NodeStatus {
            gps: Some(g),
            ..crate::sim::FakeNode::sample().status
        };
        let s = format!("{n:?}");
        assert!(
            s.contains("position: <set>") && !s.contains("151209"),
            "{s}"
        );
    }

    #[test]
    fn passphrase_debug_is_redacted_and_clear_wipes() {
        let mut p = Passphrase::new();
        assert!(p.set(b"alpha-bravo-charlie"));
        let s = format!("{p:?}");
        assert!(
            !s.contains("alpha") && !s.contains("bravo") && s.contains("redacted"),
            "{s}"
        );
        assert_eq!(p.word(1), Some(&b"bravo"[..]));
        assert_eq!(p.word(3), None);
        p.clear();
        assert!(p.is_wiped());
        assert!(!p.set(&[b'a'; PASSPHRASE_MAX + 1]));
        assert!(p.is_empty());
        assert!(p.set(&[b'a'; PASSPHRASE_MAX]));
    }
}
