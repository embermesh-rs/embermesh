//! The UI <-> node contract: plain data types and the [`UiNode`] trait the UI drives.
//!
//! Settings: one generic API for every row of the Settings pages; see [`SettingId`] and the
//! notes above it.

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
    /// Outgoing: it was typed in the phone app, not on this device.
    pub via_app: bool,
    /// Outgoing, to a channel: another one has its index now, or the node cannot tell (a message
    /// from before a restart). Its text goes there only after a question.
    pub other_channel: bool,
    /// Outgoing: an app on the card proposed it and the owner confirmed it here.
    #[cfg(feature = "apps")]
    pub by_card_app: bool,
}

/// Exactly one recipient of a message that an app on the card proposed, as
/// [`UiNode::send_target`] found it: what the confirmation page shows, and what
/// [`UiNode::send_bound`] then holds the node to. `Debug` hides [`Self::bind`].
#[cfg(feature = "apps")]
#[derive(Clone, PartialEq, Eq)]
pub struct SendTarget {
    /// Conversation the message goes to.
    pub conv: ConvId,
    /// Its kind. Only a contact that can chat ([`ContactKind::Companion`]) or a channel may be
    /// offered: a room server hands a direct message on to its members.
    pub kind: ConvKind,
    /// The name, as it came from the mesh or the phone: untrusted text.
    pub name: Name,
    /// What tells it from any other recipient. A contact: its full public key, whose first bytes
    /// the page shows. A channel: a SHA-256 over its secret and its name, which is never shown,
    /// logged or given to an app.
    pub bind: [u8; 32],
}

#[cfg(feature = "apps")]
impl core::fmt::Debug for SendTarget {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SendTarget")
            .field("conv", &self.conv)
            .field("kind", &self.kind)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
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
    /// Tells this channel from another one that takes its index later. Never shown or logged.
    pub tag: u32,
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
    /// What the reading is: the cell's charge, external power, or a cell still settling.
    pub source: BatterySource,
}

/// What a [`Battery`] reading stands for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BatterySource {
    /// The cell's voltage: `percent` is its charge.
    #[default]
    Cell,
    /// External power (USB) holds the line above any cell voltage: `percent` means nothing. The
    /// UI shows "USB".
    External,
    /// External power just went away and the cell is still recovering: no charge is shown yet.
    Settling,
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
    /// When `position_e6` was measured, on the wrapping millisecond clock of the UI; `None` where
    /// it is. An age would change every second, so the status carries the time instead.
    pub pos_at_ms: Option<u32>,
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
            .field("pos_at", &format_args!("{}", set(self.pos_at_ms.is_some())))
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
    /// There is no known path to trace.
    NoPath,
    /// The packet is no longer remembered, so it cannot be sent again as it was.
    Expired,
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
    /// What [`UiNode::message_detail`] returns for this message changed (a repeat was heard, a
    /// trace answered or timed out).
    Detail {
        /// The message.
        id: MsgId,
    },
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
    /// There is no room on the card for the EmberMesh folder.
    Full,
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
    /// The card can be read, but writes fail; the node keeps retrying.
    NotWritable,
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
    /// Backups on the card. It goes up as soon as one is complete, and a card that is lost right
    /// then keeps it: the UI tells by it whether a backup was saved.
    pub backups: u16,
    /// The last backup did not fit on the card.
    pub backup_full: bool,
    /// The card is 80% full or more.
    pub warn: bool,
    /// Something did not fit on the card, and there was no old history to delete for it.
    pub full: bool,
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

/// How full one heap region is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapUse {
    /// Usable size of the region, bytes.
    pub size: u32,
    /// Bytes allocated.
    pub used: u32,
}

/// The main stack: its size and the least that was ever free since boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StackUse {
    /// Size of the stack, bytes.
    pub size: u32,
    /// The fewest free bytes seen (the high-water mark of use).
    pub min_free: u32,
}

/// Longest reset reason [`SystemInfo`] keeps (longer text is cut).
pub const RESET_REASON_MAX: usize = 112;

/// What the "System info" app shows about the device, read when the app opens and about every
/// 5 s while it stays open. The node fills what it has: a field it cannot know stays `None` (or
/// empty), and the app leaves that row out. The firmware version and build come from
/// [`NodeStatus`]; the uptime and the card from [`NodeStatus`] and [`UiNode::storage`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemInfo {
    /// Label of the running application slot ("ota_0"); empty when not known.
    pub slot: heapless::String<8>,
    /// Length of the running image, bytes (from its header).
    pub image_bytes: Option<u32>,
    /// Size of the slot the image runs from, bytes.
    pub slot_bytes: Option<u32>,
    /// Static RAM, bytes: `.data` plus `.bss`, less the heap arrays in `.bss` (the heap rows
    /// report those).
    pub static_ram: Option<u32>,
    /// The internal heap (the regions that stay readable with the flash cache off).
    pub heap_internal: Option<HeapUse>,
    /// The PSRAM heap; `None` on a board without PSRAM.
    pub heap_psram: Option<HeapUse>,
    /// The main stack, which the main executor's tasks share.
    pub stack: Option<StackUse>,
    /// Why the chip last reset.
    pub reset_reason: heapless::String<RESET_REASON_MAX>,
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
    /// List one folder of the card. A newer request replaces a running one. Accepted only while
    /// the card is ready; the list comes back through [`UiNode::take_folder`].
    ListFolder(FolderId),
}

/// A folder of the card: the first cluster of its data, `None` for the root.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FolderId(pub Option<u32>);

/// One entry of a folder of the card. The name is printable ASCII (the card's other bytes are
/// already `?`), and the UI still draws nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRow {
    /// `NAME.EXT`, at most 12 bytes.
    pub name: heapless::String<12>,
    /// A folder or a file.
    pub kind: FileKind,
    /// The entry is hidden or a system file.
    pub hidden: bool,
}

/// What an entry of a folder is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// A folder, to list with [`StorageCommand::ListFolder`].
    Folder(FolderId),
    /// A file of this many bytes.
    File {
        /// Its size.
        bytes: u32,
    },
}

/// The entries of a folder: folders first, then by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderRows {
    /// The entries kept (at most 200).
    pub rows: alloc::vec::Vec<FileRow>,
    /// There are more than `rows`.
    pub more: bool,
}

/// Why a folder could not be listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderError {
    /// The card did not answer.
    Card,
    /// The folder's structure on the card is damaged.
    Damaged,
}

/// The answer to a [`StorageCommand::ListFolder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderList {
    /// The folder asked about; the UI drops a list for another one.
    pub folder: FolderId,
    /// What is in it, or why not.
    pub result: Result<FolderRows, FolderError>,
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

// ---- generic settings ---------------------------------------------------------------------------
//
// Every setting the Settings pages can edit, behind one small API. For the UI:
//
// - Each row is a [`SettingId`]. [`SettingId::ALL`] lists them in menu order and
//   [`SettingId::page`] says which page each belongs to.
// - [`UiNode::setting`] returns a [`SettingState`]: the descriptor ([`SettingDesc`]: what editor
//   to use ([`SettingKind`]), whether a restart is needed, which confirm sheet to show
//   ([`ConfirmClass`]), whether the node supports it and why not, read-only, and when the row is
//   greyed ([`SettingDesc::enabled_when`])), the value in effect, and the saved value waiting
//   for a restart (`pending`). `None`: the node has no settings API (the default) or does not
//   know this setting; hide the row.
// - Before Save, [`UiNode::setting_check`] validates a value with no side effect (the default
//   runs [`SettingDesc::check`]: ranges, lengths, charsets, the PIN rule). The node checks again
//   when it applies it; its word is final.
// - [`UiNode::setting_set`] queues the change (one at a time: a second one while the first
//   waits answers [`SetError::Busy`]). The result comes back from
//   [`UiNode::take_setting_result`] (poll it on every sync; the node also signals a change). A
//   refusal carries the node's own message ([`SetError::Refused`], show it as
//   "Not saved: <reason>"). Actions ([`SettingKind::Action`]: restart, power off, factory reset,
//   set fixed location from GPS) take [`SettingValue::Action`].
// - Lists ([`SettingKind::List`], the find-me allow list) change with
//   [`UiNode::setting_list_add`] and [`UiNode::setting_list_remove`], one entry per call, by the
//   contact's 8-byte key prefix ([`ContactSummary::key_prefix8`]).
// - [`UiNode::settings_rev`] moves whenever any value (or `pending`) may have changed, from the
//   screen or from the phone app or the CLI: read the visible rows again then.
//   [`UiNode::restart_pending`] is true while any saved value waits for a restart (the menu's
//   "Restart to apply" row).
// - Display prefs: [`UiNode::display_prefs`] gives the screen timeout, brightness and
//   wake-on-message the UI must apply ([`DisplayPrefs`]); they are also ordinary settings
//   ([`SettingId::ScreenTimeout`], [`SettingId::Brightness`], [`SettingId::WakeOnMessage`]).
//   [`UiNode::preview_brightness`] lights the panel at a value while its editor is open
//   (`None` ends the preview and goes back to the saved value).
//
// The older name/radio/TX/restart calls ([`SettingsCommand`], [`UiNode::settings_command`],
// [`NodeEvent::Settings`]) keep working; the same settings are also reachable here.

/// The rule a time zone off the quarter hour breaks.
pub const TZ_STEP_RULE: &str = "Time zone must be in 15-minute steps";

/// Longest message a refusal carries, in bytes (a longer node reply is cut at a character
/// boundary).
pub const REASON_MAX: usize = 64;
/// Most entries a list setting holds.
pub const SETTING_LIST_MAX: usize = 8;
/// A list entry: the first 8 bytes of a contact's public key.
pub type KeyPrefix = [u8; 8];
/// The entries of a list setting.
pub type KeyList = heapless::Vec<KeyPrefix, SETTING_LIST_MAX>;

/// One row of the Settings pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SettingId {
    // Device
    /// Node name (`set name`).
    Name,
    /// Low battery alert, mV (`set v.batteryalert`): Off, Default or 1-5000.
    BatteryAlert,
    // Radio
    /// Frequency, bandwidth, SF and CR together (`set radio`); presets and the custom editor.
    Radio,
    /// Transmit power, dBm (`set tx`).
    TxPower,
    /// Airtime factor 0-9 (`set af`).
    AirtimeFactor,
    /// Path hash size: bytes of each repeater ID in a route, 1-3 (`set path.hash.mode` 0-2).
    PathHashMode,
    /// Extra acknowledgements for direct messages (`set multi.acks`).
    MultiAcks,
    /// RX boosted gain (`set radio.rxgain`).
    RxGainBoost,
    /// FEM RX gain (`set radio.fem.rxgain`); unsupported where the board has no switchable FEM.
    FemRxGain,
    /// RX duty cycle (`set rxduty`), after a restart.
    RxDutyCycle,
    /// Adaptive CAD (`set cad.auto`).
    CadAuto,
    /// CAD detection offset (`set cad.offset`).
    CadOffset,
    /// CAD probe interval, s; 0 = off (`set probe.interval`).
    CadProbeInterval,
    /// CAD busy cap, %; 0 = off (`set cad.busycap`).
    CadBusyCap,
    /// Client repeat, off-grid (`set repeat`).
    ClientRepeat,
    // Bluetooth
    /// Bluetooth on or off (takes effect at once).
    Bluetooth,
    /// Bluetooth name (`set ble.name`), after a restart.
    BleName,
    /// Pairing PIN (the app's `SET_DEVICE_PIN`), after a restart. Never logged.
    BlePin,
    // Mesh
    /// New contacts wait to be added by hand (the app's manual-add switch).
    ManualAdd,
    /// Contact types added automatically: bits [`AUTO_ADD_CHAT`], [`AUTO_ADD_REPEATER`],
    /// [`AUTO_ADD_ROOM`], [`AUTO_ADD_SENSOR`].
    AutoAddTypes,
    /// A full contact table replaces its oldest contact.
    OverwriteOldest,
    /// Furthest a contact may be to be added automatically, hops; 0 = any distance.
    AutoAddMaxHops,
    /// Contacts allowed to start this node's find-me alert (`set find.allow` / `find.deny`).
    FindAllow,
    /// The app's notice contact for node events (`set v.contact`).
    ContactNotices,
    /// Flood retries for an unacknowledged direct message; 0 = off (`set flood.retry`).
    FloodRetries,
    /// Wait before a flood retry, ms; 0 = auto (`set flood.retry.wait`).
    FloodRetryWait,
    /// The default flood scope's name, read-only (the phone app sets it).
    DefaultFloodScope,
    /// Damaged-packet recovery: 0 off, 1 on, 2 on for all keys (`dmg on|off`, `set dmg.all`).
    DataMessages,
    /// Set the clock from mesh traffic (`set meshtimesync`).
    MeshTimeSync,
    /// The named time zone (a [`crate::tz`] zone id; 0 is the manual offset). Saved by this port
    /// only (T-Deck builds); `set tz.offset` sets it back to 0.
    TimeZoneName,
    /// The manual offset, minutes (`set tz.offset`, which takes hours): the one in effect while
    /// the zone is 0, "Manual offset".
    TimeZone,
    // Location
    /// Advert location: 0 none, 1 share GPS, 2 fixed (`set advert.loc`).
    AdvertLocation,
    /// Fixed latitude, decimal degrees (`set lat`).
    FixedLat,
    /// Fixed longitude, decimal degrees (`set lon`).
    FixedLon,
    /// Copy the GPS position to the fixed one (`gps setloc`).
    SetLocationFromGps,
    /// Telemetry, base: 0 deny, 1 per contact, 2 allow.
    TelemetryBase,
    /// Telemetry, location: 0 deny, 1 per contact, 2 allow.
    TelemetryLocation,
    /// Telemetry, environment: 0 deny, 1 per contact, 2 allow.
    TelemetryEnvironment,
    /// GPS receiver on or off (`gps on|off`).
    Gps,
    /// GPS update interval, s; 0 = always on (`set gps duty`).
    GpsInterval,
    /// First-fix timeout, s; 0 = no limit (`gps firstfix`).
    GpsFirstFix,
    /// Longest GPS standby between fixes, s; 0 = power off between fixes (`set gps standby`).
    GpsStandby,
    // Display
    /// Screen timeout, s.
    ScreenTimeout,
    /// Backlight brightness, %.
    Brightness,
    /// Wake the screen when a message arrives (while no phone app is connected).
    WakeOnMessage,
    // Sound
    /// How loud apps play sounds: 0 off, 1 low, 2 medium, 3 high.
    AppVolume,
    // Storage
    /// Keep extra contacts on the card (`set contacts.overflow`).
    ContactOverflow,
    // Danger zone
    /// Restart now (`reboot`).
    Restart,
    /// Power off (`poweroff`).
    PowerOff,
    /// Erase identity, contacts, channels, settings and pairings (`erase`).
    FactoryReset,
}

/// The Settings page a row belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsPage {
    /// Device.
    Device,
    /// Radio.
    Radio,
    /// Radio, Advanced.
    RadioAdvanced,
    /// Bluetooth.
    Bluetooth,
    /// Mesh.
    Mesh,
    /// Location.
    Location,
    /// Display.
    Display,
    /// Sound.
    Sound,
    /// Storage.
    Storage,
    /// Danger zone.
    Danger,
}

/// Auto-add type bit: chat nodes (MeshCore `AUTO_ADD_CHAT`).
pub const AUTO_ADD_CHAT: u8 = 1 << 1;
/// Auto-add type bit: repeaters.
pub const AUTO_ADD_REPEATER: u8 = 1 << 2;
/// Auto-add type bit: room servers.
pub const AUTO_ADD_ROOM: u8 = 1 << 3;
/// Auto-add type bit: sensors.
pub const AUTO_ADD_SENSOR: u8 = 1 << 4;

/// Characters a text setting accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextCharset {
    /// Printable UTF-8 without `[ ] \ : , ? *` (the CLI's name rule).
    Name,
    /// A signed decimal number: digits, one `.`, a leading `-`.
    Decimal,
}

/// A numeric setting's editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntSpec {
    /// Lowest ordinary value.
    pub min: i32,
    /// Highest ordinary value.
    pub max: i32,
    /// Up/Down step.
    pub step: i32,
    /// The big step of `[-10]`/`[+10]` (0: none).
    pub coarse: i32,
    /// Unit shown after the value ("s", "%", "dBm", ...; may be empty).
    pub unit: &'static str,
    /// Values outside `min..=max` with a name ("Off", "Auto", "Any", "Default"), shown as a chip
    /// below `min`. Typing 0 selects the one whose value is 0.
    pub special: &'static [(i32, &'static str)],
    /// Log-step mode: Up/Down walk these values instead of `step` (empty: linear).
    pub log_steps: &'static [i32],
}

impl IntSpec {
    /// Whether `v` is in range or one of the special values.
    pub fn accepts(&self, v: i32) -> bool {
        (self.min..=self.max).contains(&v) || self.special.iter().any(|&(s, _)| s == v)
    }
}

/// One choice of an enum setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnumOption {
    /// The value ([`SettingValue::Int`]).
    pub value: i32,
    /// Label.
    pub label: &'static str,
    /// One-line description.
    pub desc: &'static str,
}

/// What editor a setting uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingKind {
    /// On/off ([`SettingValue::Bool`]).
    Toggle,
    /// A number ([`SettingValue::Int`]).
    Int(IntSpec),
    /// One of a few choices ([`SettingValue::Int`] holding the option's value).
    Enum(&'static [EnumOption]),
    /// Several named bits ([`SettingValue::Bits`]): `(mask, label)`.
    Bits(&'static [(u8, &'static str)]),
    /// Text ([`SettingValue::Text`]) of at most `max` bytes.
    Text {
        /// Longest, in bytes.
        max: u8,
        /// Accepted characters.
        charset: TextCharset,
    },
    /// A pairing PIN ([`SettingValue::Pin`]): 0 (the default PIN) or 100000-999999.
    Pin,
    /// A list of contacts ([`SettingValue::List`]) of at most `max` entries.
    List {
        /// Most entries.
        max: u8,
    },
    /// Frequency, bandwidth, SF and CR ([`SettingValue::Radio`]).
    Radio,
    /// A button ([`SettingValue::Action`]).
    Action,
}

/// The confirm sheet a change needs before it is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmClass {
    /// None: the change applies at once.
    None,
    /// Radio change warning; Cancel is the default.
    Radio,
    /// Bluetooth on/off warning; Cancel is the default.
    Ble,
    /// PIN change warning; Cancel is the default.
    Pin,
    /// Client repeat warning; Cancel is the default.
    Repeat,
    /// Plain confirmation; Save is the default (set fixed location from GPS).
    Save,
    /// Restart now; Restart is the default.
    Restart,
    /// Power off warning; Cancel is the default.
    PowerOff,
    /// Factory reset: the two-step sheet and typed-name screen.
    Erase,
}

/// When a row is usable: another setting's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Condition {
    /// The other setting is on, or not 0.
    NonZero,
    /// The other setting holds exactly this value.
    Equals(i32),
}

/// A setting's descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingDesc {
    /// Which setting.
    pub id: SettingId,
    /// Editor.
    pub kind: SettingKind,
    /// A change applies after a restart (the row shows a "restart" tag).
    pub restart: bool,
    /// Confirm sheet.
    pub confirm: ConfirmClass,
    /// The node supports it now (false: grey the row and show `reason`).
    pub supported: bool,
    /// Why not, when not supported (empty otherwise).
    pub reason: &'static str,
    /// Shown, not editable.
    pub read_only: bool,
    /// The row is greyed unless this other setting meets the condition.
    pub enabled_when: Option<(SettingId, Condition)>,
}

/// A setting's value.
///
/// `Debug` never prints a PIN.
#[derive(Clone, PartialEq, Eq)]
pub enum SettingValue {
    /// [`SettingKind::Toggle`].
    Bool(bool),
    /// [`SettingKind::Int`] and [`SettingKind::Enum`].
    Int(i32),
    /// [`SettingKind::Bits`].
    Bits(u8),
    /// [`SettingKind::Text`].
    Text(Name),
    /// [`SettingKind::Pin`].
    Pin(u32),
    /// [`SettingKind::List`].
    List(KeyList),
    /// [`SettingKind::Radio`].
    Radio(RadioParams),
    /// [`SettingKind::Action`]: run it.
    Action,
}

impl core::fmt::Debug for SettingValue {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            SettingValue::Bool(b) => f.debug_tuple("Bool").field(b).finish(),
            SettingValue::Int(v) => f.debug_tuple("Int").field(v).finish(),
            SettingValue::Bits(v) => f.debug_tuple("Bits").field(v).finish(),
            SettingValue::Text(t) => f.debug_tuple("Text").field(t).finish(),
            SettingValue::Pin(_) => f.write_str("Pin(<redacted>)"),
            SettingValue::List(l) => f.debug_tuple("List").field(&l.len()).finish(),
            SettingValue::Radio(r) => f.debug_tuple("Radio").field(r).finish(),
            SettingValue::Action => f.write_str("Action"),
        }
    }
}

/// A setting as the node reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingState {
    /// Descriptor.
    pub desc: SettingDesc,
    /// The value in effect.
    pub value: SettingValue,
    /// The saved value waiting for a restart, when it differs from `value`.
    pub pending: Option<SettingValue>,
}

/// A bounded message: a node's refusal, or the rule a value broke.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Reason {
    buf: [u8; REASON_MAX],
    len: u8,
}

impl Reason {
    /// An empty message.
    pub const fn new() -> Self {
        Reason {
            buf: [0; REASON_MAX],
            len: 0,
        }
    }

    /// `s`, cut to [`REASON_MAX`] bytes at a character boundary.
    pub fn from_str_lossy(s: &str) -> Self {
        let mut n = s.len().min(REASON_MAX);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        let mut r = Reason::new();
        r.buf[..n].copy_from_slice(&s.as_bytes()[..n]);
        r.len = n as u8; // at most REASON_MAX (64)
        r
    }

    /// Bytes that may not be UTF-8 (a node reply), lossily: invalid sequences end the text,
    /// control bytes become spaces.
    pub fn from_bytes_lossy(b: &[u8]) -> Self {
        let valid = match core::str::from_utf8(b) {
            Ok(s) => s,
            // The prefix up to the error is valid UTF-8.
            Err(e) => core::str::from_utf8(&b[..e.valid_up_to()]).unwrap_or_default(),
        };
        let mut r = Self::from_str_lossy(valid);
        for c in &mut r.buf[..usize::from(r.len)] {
            if *c < 0x20 || *c == 0x7F {
                *c = b' ';
            }
        }
        r
    }

    /// The text.
    pub fn as_str(&self) -> &str {
        // Only whole UTF-8 characters are ever stored.
        core::str::from_utf8(&self.buf[..usize::from(self.len)]).unwrap_or_default()
    }
}

impl Default for Reason {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for Reason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl core::fmt::Display for Reason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a setting change did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOutcome {
    /// Saved and in effect.
    Applied,
    /// Saved; in effect after a restart.
    RestartPending,
    /// The node is restarting (restart, factory reset).
    Restarting,
    /// The node is powering off.
    PoweringOff,
}

/// Why a setting change was not made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetError {
    /// Another change is still being applied; try again.
    Busy,
    /// Not on this node, not supported now, or read-only.
    Unavailable,
    /// The value breaks the descriptor's rule (the UI's check, before the node saw it).
    Invalid(Reason),
    /// The node refused it; its own message.
    Refused(Reason),
}

/// The result of a [`UiNode::setting_set`] (or a list change).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingResult {
    /// Which setting.
    pub id: SettingId,
    /// What came of it.
    pub result: Result<SetOutcome, SetError>,
}

/// The display preferences the UI applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayPrefs {
    /// Idle time before the screen goes off, s (5-300).
    pub screen_off_s: u16,
    /// Backlight, % (10-100).
    pub brightness_pct: u8,
    /// Wake the screen when a message arrives and no phone app is connected.
    pub wake_on_message: bool,
}

impl DisplayPrefs {
    /// The screen timeout in ms.
    pub fn screen_off_ms(&self) -> u32 {
        u32::from(self.screen_off_s) * 1000
    }
}

impl Default for DisplayPrefs {
    /// 60 s, full brightness, wake on message (the prefs' defaults).
    fn default() -> Self {
        DisplayPrefs {
            screen_off_s: 60,
            brightness_pct: 100,
            wake_on_message: true,
        }
    }
}

const NO_SPECIAL: &[(i32, &str)] = &[];
const LINEAR: &[i32] = &[];

const fn int(min: i32, max: i32, step: i32, coarse: i32, unit: &'static str) -> SettingKind {
    SettingKind::Int(IntSpec {
        min,
        max,
        step,
        coarse,
        unit,
        special: NO_SPECIAL,
        log_steps: LINEAR,
    })
}

const fn int_sp(
    min: i32,
    max: i32,
    step: i32,
    coarse: i32,
    unit: &'static str,
    special: &'static [(i32, &'static str)],
) -> SettingKind {
    SettingKind::Int(IntSpec {
        min,
        max,
        step,
        coarse,
        unit,
        special,
        log_steps: LINEAR,
    })
}

/// The log steps of the GPS intervals, s.
pub const GPS_LOG_STEPS: &[i32] = &[10, 30, 60, 300, 900, 3600, 21_600, 86_400, 604_800];

const TELEMETRY: &[EnumOption] = &[
    EnumOption {
        value: 0,
        label: "Deny",
        desc: "Nobody may request it.",
    },
    EnumOption {
        value: 1,
        label: "Per contact",
        desc: "Only contacts you allowed in the phone app.",
    },
    EnumOption {
        value: 2,
        label: "Allow",
        desc: "Anyone may request it.",
    },
];

const PATH_HASH: &[EnumOption] = &[
    EnumOption {
        value: 0,
        label: "1 byte",
        desc: "Shortest routes; fine for small meshes.",
    },
    EnumOption {
        value: 1,
        label: "2 bytes",
        desc: "The default.",
    },
    EnumOption {
        value: 2,
        label: "3 bytes",
        desc: "Safest in very large meshes.",
    },
];

const DMG: &[EnumOption] = &[
    EnumOption {
        value: 0,
        label: "Off",
        desc: "Damaged packets are dropped.",
    },
    EnumOption {
        value: 1,
        label: "On",
        desc: "Recover damaged messages from contacts.",
    },
    EnumOption {
        value: 2,
        label: "All",
        desc: "Also try keys whose hash does not match.",
    },
];

const ADVERT_LOC: &[EnumOption] = &[
    EnumOption {
        value: 0,
        label: "None",
        desc: "Adverts carry no location.",
    },
    EnumOption {
        value: 1,
        label: "Share GPS",
        desc: "Adverts carry the GPS position.",
    },
    EnumOption {
        value: 2,
        label: "Fixed",
        desc: "Adverts carry the fixed position below.",
    },
];

const VOLUME: &[EnumOption] = &[
    EnumOption {
        value: 0,
        label: "Off",
        desc: "Apps make no sound.",
    },
    EnumOption {
        value: 1,
        label: "Low",
        desc: "The default.",
    },
    EnumOption {
        value: 2,
        label: "Medium",
        desc: "Louder.",
    },
    EnumOption {
        value: 3,
        label: "High",
        desc: "The loudest.",
    },
];

const AUTO_ADD_BITS: &[(u8, &str)] = &[
    (AUTO_ADD_CHAT, "Chat"),
    (AUTO_ADD_REPEATER, "Repeater"),
    (AUTO_ADD_ROOM, "Room"),
    (AUTO_ADD_SENSOR, "Sensor"),
];

impl SettingId {
    /// Every setting, in menu order.
    pub const ALL: &'static [SettingId] = &[
        SettingId::Name,
        SettingId::BatteryAlert,
        SettingId::Radio,
        SettingId::TxPower,
        SettingId::AirtimeFactor,
        SettingId::PathHashMode,
        SettingId::MultiAcks,
        SettingId::RxGainBoost,
        SettingId::FemRxGain,
        SettingId::RxDutyCycle,
        SettingId::CadAuto,
        SettingId::CadOffset,
        SettingId::CadProbeInterval,
        SettingId::CadBusyCap,
        SettingId::ClientRepeat,
        SettingId::Bluetooth,
        SettingId::BleName,
        SettingId::BlePin,
        SettingId::ManualAdd,
        SettingId::AutoAddTypes,
        SettingId::OverwriteOldest,
        SettingId::AutoAddMaxHops,
        SettingId::FindAllow,
        SettingId::ContactNotices,
        SettingId::FloodRetries,
        SettingId::FloodRetryWait,
        SettingId::DefaultFloodScope,
        SettingId::DataMessages,
        SettingId::MeshTimeSync,
        SettingId::TimeZoneName,
        SettingId::TimeZone,
        SettingId::AdvertLocation,
        SettingId::FixedLat,
        SettingId::FixedLon,
        SettingId::SetLocationFromGps,
        SettingId::TelemetryBase,
        SettingId::TelemetryLocation,
        SettingId::TelemetryEnvironment,
        SettingId::Gps,
        SettingId::GpsInterval,
        SettingId::GpsFirstFix,
        SettingId::GpsStandby,
        SettingId::ScreenTimeout,
        SettingId::Brightness,
        SettingId::WakeOnMessage,
        SettingId::AppVolume,
        SettingId::ContactOverflow,
        SettingId::Restart,
        SettingId::PowerOff,
        SettingId::FactoryReset,
    ];

    /// The page the row is on.
    pub fn page(self) -> SettingsPage {
        use SettingId::*;
        match self {
            Name | BatteryAlert => SettingsPage::Device,
            Radio | TxPower => SettingsPage::Radio,
            AirtimeFactor | PathHashMode | MultiAcks | RxGainBoost | FemRxGain | RxDutyCycle
            | CadAuto | CadOffset | CadProbeInterval | CadBusyCap | ClientRepeat => {
                SettingsPage::RadioAdvanced
            }
            Bluetooth | BleName | BlePin => SettingsPage::Bluetooth,
            ManualAdd | AutoAddTypes | OverwriteOldest | AutoAddMaxHops | FindAllow
            | ContactNotices | FloodRetries | FloodRetryWait | DefaultFloodScope | DataMessages
            | MeshTimeSync | TimeZoneName | TimeZone => SettingsPage::Mesh,
            AdvertLocation | FixedLat | FixedLon | SetLocationFromGps | TelemetryBase
            | TelemetryLocation | TelemetryEnvironment | Gps | GpsInterval | GpsFirstFix
            | GpsStandby => SettingsPage::Location,
            ScreenTimeout | Brightness | WakeOnMessage => SettingsPage::Display,
            AppVolume => SettingsPage::Sound,
            ContactOverflow => SettingsPage::Storage,
            Restart | PowerOff | FactoryReset => SettingsPage::Danger,
        }
    }

    /// The descriptor as far as it is fixed: what a node reports unless it knows better (it
    /// fills `supported` and `reason`, and the TX power range from its board).
    pub fn base_desc(self) -> SettingDesc {
        use SettingId::*;
        let (kind, restart, confirm) = match self {
            Name => (
                SettingKind::Text {
                    max: NODE_NAME_MAX as u8,
                    charset: TextCharset::Name,
                },
                false,
                ConfirmClass::None,
            ),
            BatteryAlert => (
                int_sp(1, 5000, 50, 500, "mV", &[(0, "Off"), (-1, "Default")]),
                false,
                ConfirmClass::None,
            ),
            Radio => (SettingKind::Radio, true, ConfirmClass::Radio),
            TxPower => (int(-9, 30, 1, 0, "dBm"), true, ConfirmClass::Radio),
            AirtimeFactor => (int(0, 9, 1, 0, ""), false, ConfirmClass::None),
            PathHashMode => (SettingKind::Enum(PATH_HASH), false, ConfirmClass::None),
            MultiAcks | RxGainBoost | FemRxGain | CadAuto | ManualAdd | OverwriteOldest
            | ContactNotices | MeshTimeSync | Gps | WakeOnMessage | ContactOverflow => {
                (SettingKind::Toggle, false, ConfirmClass::None)
            }
            RxDutyCycle => (SettingKind::Toggle, true, ConfirmClass::None),
            CadOffset => (int(-8, 12, 1, 0, ""), false, ConfirmClass::None),
            CadProbeInterval => (
                int_sp(10, 255, 5, 30, "s", &[(0, "Off")]),
                false,
                ConfirmClass::None,
            ),
            CadBusyCap => (
                int_sp(10, 90, 5, 0, "%", &[(0, "Off")]),
                false,
                ConfirmClass::None,
            ),
            ClientRepeat => (SettingKind::Toggle, false, ConfirmClass::Repeat),
            Bluetooth => (SettingKind::Toggle, false, ConfirmClass::Ble),
            BleName => (
                SettingKind::Text {
                    max: NODE_NAME_MAX as u8,
                    charset: TextCharset::Name,
                },
                true,
                ConfirmClass::None,
            ),
            BlePin => (SettingKind::Pin, true, ConfirmClass::Pin),
            AutoAddTypes => (SettingKind::Bits(AUTO_ADD_BITS), false, ConfirmClass::None),
            AutoAddMaxHops => (
                int_sp(1, 64, 1, 10, "hops", &[(0, "Any")]),
                false,
                ConfirmClass::None,
            ),
            FindAllow => (
                SettingKind::List {
                    max: SETTING_LIST_MAX as u8,
                },
                false,
                ConfirmClass::None,
            ),
            FloodRetries => (
                int_sp(1, 3, 1, 0, "", &[(0, "Off")]),
                false,
                ConfirmClass::None,
            ),
            FloodRetryWait => (
                int_sp(500, 30_000, 500, 5000, "ms", &[(0, "Auto")]),
                false,
                ConfirmClass::None,
            ),
            DefaultFloodScope => (
                SettingKind::Text {
                    max: 30,
                    charset: TextCharset::Name,
                },
                false,
                ConfirmClass::None,
            ),
            DataMessages => (SettingKind::Enum(DMG), false, ConfirmClass::None),
            TimeZoneName => (
                SettingKind::Enum(&crate::tz::OPTIONS),
                false,
                ConfirmClass::None,
            ),
            TimeZone => (int(-720, 840, 15, 60, "min"), false, ConfirmClass::None),
            AdvertLocation => (SettingKind::Enum(ADVERT_LOC), false, ConfirmClass::None),
            FixedLat | FixedLon => (
                SettingKind::Text {
                    max: 12,
                    charset: TextCharset::Decimal,
                },
                false,
                ConfirmClass::None,
            ),
            SetLocationFromGps => (SettingKind::Action, false, ConfirmClass::Save),
            TelemetryBase | TelemetryLocation | TelemetryEnvironment => {
                (SettingKind::Enum(TELEMETRY), false, ConfirmClass::None)
            }
            GpsInterval => (
                SettingKind::Int(IntSpec {
                    min: 10,
                    max: 604_800,
                    step: 10,
                    coarse: 0,
                    unit: "s",
                    special: &[(0, "Always on")],
                    log_steps: GPS_LOG_STEPS,
                }),
                false,
                ConfirmClass::None,
            ),
            GpsFirstFix => (
                SettingKind::Int(IntSpec {
                    min: 1,
                    max: 86_400,
                    step: 10,
                    coarse: 0,
                    unit: "s",
                    special: &[(0, "No limit")],
                    log_steps: GPS_LOG_STEPS,
                }),
                false,
                ConfirmClass::None,
            ),
            GpsStandby => (
                SettingKind::Int(IntSpec {
                    min: 1,
                    max: 604_800,
                    step: 10,
                    coarse: 0,
                    unit: "s",
                    special: &[(0, "Power off")],
                    log_steps: GPS_LOG_STEPS,
                }),
                false,
                ConfirmClass::None,
            ),
            ScreenTimeout => (int(5, 300, 5, 30, "s"), false, ConfirmClass::None),
            Brightness => (int(10, 100, 10, 0, "%"), false, ConfirmClass::None),
            AppVolume => (SettingKind::Enum(VOLUME), false, ConfirmClass::None),
            Restart => (SettingKind::Action, false, ConfirmClass::Restart),
            PowerOff => (SettingKind::Action, false, ConfirmClass::PowerOff),
            FactoryReset => (SettingKind::Action, false, ConfirmClass::Erase),
        };
        let enabled_when = match self {
            FloodRetryWait => Some((FloodRetries, Condition::NonZero)),
            FixedLat | FixedLon => Some((AdvertLocation, Condition::Equals(2))),
            TimeZone => Some((
                TimeZoneName,
                Condition::Equals(i32::from(crate::tz::MANUAL)),
            )),
            GpsInterval | GpsFirstFix | GpsStandby => Some((Gps, Condition::NonZero)),
            _ => None,
        };
        SettingDesc {
            id: self,
            kind,
            restart,
            confirm,
            supported: true,
            reason: "",
            read_only: matches!(self, DefaultFloodScope),
            enabled_when,
        }
    }
}

/// `{}` into a [`Reason`].
fn reason_fmt(args: core::fmt::Arguments<'_>) -> Reason {
    let mut s: heapless::String<REASON_MAX> = heapless::String::new();
    // A longer text is cut: `write_fmt` stops at the first piece that does not fit.
    let _ = core::fmt::Write::write_fmt(&mut s, args);
    Reason::from_str_lossy(&s)
}

/// Whether `t` is a signed decimal number (`-12.5`, `7`, `.5`).
fn is_decimal(t: &str) -> bool {
    let body = t.strip_prefix('-').unwrap_or(t);
    let mut dots = 0;
    let mut digits = 0;
    for c in body.chars() {
        match c {
            '0'..='9' => digits += 1,
            '.' => dots += 1,
            _ => return false,
        }
    }
    digits > 0 && dots <= 1
}

impl SettingDesc {
    /// Checks `v` against the descriptor (no side effect): the value's type fits the kind, a
    /// number is in range or special, text fits its length and charset, a PIN is 0 or
    /// 100000-999999, a radio is 150-2500 MHz, SF 5-12, CR 5-8. The node checks again.
    pub fn check(&self, v: &SettingValue) -> Result<(), SetError> {
        if !self.supported || self.read_only {
            return Err(SetError::Unavailable);
        }
        let bad = |s: &str| Err(SetError::Invalid(Reason::from_str_lossy(s)));
        match (&self.kind, v) {
            (SettingKind::Toggle, SettingValue::Bool(_)) => Ok(()),
            (SettingKind::Int(spec), SettingValue::Int(x)) => {
                if self.id == SettingId::TimeZone && x % 15 != 0 {
                    // The clock keeps the offset in quarter hours.
                    bad(TZ_STEP_RULE)
                } else if spec.accepts(*x) {
                    Ok(())
                } else {
                    Err(SetError::Invalid(reason_fmt(format_args!(
                        "Must be {} to {}{}{}",
                        spec.min,
                        spec.max,
                        if spec.unit.is_empty() { "" } else { " " },
                        spec.unit
                    ))))
                }
            }
            (SettingKind::Enum(opts), SettingValue::Int(x)) => {
                if opts.iter().any(|o| o.value == *x) {
                    Ok(())
                } else {
                    bad("Not one of the choices")
                }
            }
            (SettingKind::Bits(names), SettingValue::Bits(b)) => {
                let all = names.iter().fold(0u8, |a, &(m, _)| a | m);
                if b & !all == 0 {
                    Ok(())
                } else {
                    bad("Unknown choice")
                }
            }
            (SettingKind::Text { max, charset }, SettingValue::Text(t)) => {
                if t.is_empty() {
                    return bad("Must not be empty");
                }
                if t.len() > usize::from(*max) {
                    return Err(SetError::Invalid(reason_fmt(format_args!(
                        "At most {max} bytes"
                    ))));
                }
                if t.chars().any(char::is_control) {
                    return bad("No control characters");
                }
                match charset {
                    TextCharset::Name
                        if t.bytes().any(|b| {
                            matches!(b, b'[' | b']' | b'\\' | b':' | b',' | b'?' | b'*')
                        }) =>
                    {
                        bad("Cannot contain [ ] \\ : , ? *")
                    }
                    TextCharset::Decimal if !is_decimal(t) => bad("Must be a decimal number"),
                    _ => Ok(()),
                }
            }
            (SettingKind::Pin, SettingValue::Pin(p)) => {
                if *p == 0 || (100_000..=999_999).contains(p) {
                    Ok(())
                } else {
                    bad("PIN must be 6 digits, not starting with 0, or 0")
                }
            }
            (SettingKind::List { max }, SettingValue::List(l)) => {
                if l.len() <= usize::from(*max) {
                    Ok(())
                } else {
                    Err(SetError::Invalid(reason_fmt(format_args!(
                        "List full ({max})"
                    ))))
                }
            }
            (SettingKind::Radio, SettingValue::Radio(r)) => {
                if !(150_000..=2_500_000).contains(&r.freq_khz) {
                    bad("Frequency must be 150 to 2500 MHz")
                } else if !(5..=12).contains(&r.sf) {
                    bad("SF must be 5 to 12")
                } else if !(5..=8).contains(&r.cr) {
                    bad("CR must be 4/5 to 4/8")
                } else if r.bw_hz == 0 {
                    bad("Pick a bandwidth")
                } else {
                    Ok(())
                }
            }
            (SettingKind::Action, SettingValue::Action) => Ok(()),
            _ => bad("Wrong kind of value"),
        }
    }
}

/// Most hops of a path the detail keeps.
pub const HOPS_MAX: usize = 16;
/// Most distinct repeaters counted per sent message.
pub const REPEATS_MAX: usize = 12;

/// One hop of a path: a repeater, as its hash and, when a known contact's key starts with the
/// hash, that contact's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hop {
    /// The hash bytes (the first `size` are meaningful).
    pub hash: [u8; 3],
    /// Bytes of the hash (1 to 3).
    pub size: u8,
    /// The name of the contact the hash points to, when exactly one known contact matches
    /// (repeaters first).
    pub name: Option<Name>,
    /// Several known contacts match the hash, so it names none of them for sure.
    pub ambiguous: bool,
    /// Trace only: the SNR this hop heard the packet at, in quarter dB.
    pub snr_x4: Option<i8>,
}

/// The state of the trace the user asked for on a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceView {
    /// None was sent for this message.
    Idle,
    /// Sent; the answer has not come back.
    Waiting,
    /// No answer came in time.
    TimedOut,
    /// The node could not send it.
    Failed,
    /// The answer: the hops and the SNR it came back at.
    Done {
        /// The hops, with the SNR each heard the packet at.
        hops: alloc::boxed::Box<heapless::Vec<Hop, HOPS_MAX>>,
        /// The SNR we heard it at, in quarter dB.
        end_snr_x4: i8,
    },
}

/// What the message sheet shows beyond the message: how it travelled, or who repeated it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MsgDetail {
    /// Received: the hops of the path it took, first repeater first (the first
    /// [`HOPS_MAX`]; `hop_count` is the full count).
    pub hops: heapless::Vec<Hop, HOPS_MAX>,
    /// Received: the hop count of a flood path.
    pub hop_count: u8,
    /// Received: the RSSI, in dBm.
    pub rssi_dbm: Option<i16>,
    /// Sent: the repeaters heard re-transmitting the packet.
    pub repeats: heapless::Vec<Hop, REPEATS_MAX>,
    /// Sent: more than [`REPEATS_MAX`] repeaters were heard.
    pub repeats_more: bool,
    /// Sent: repeats are counted for this message (it was flooded and is still remembered).
    pub repeats_tracked: bool,
    /// Sent: the packet can be flooded again as it was.
    pub can_resend: bool,
    /// The trace asked for on this message.
    pub trace: TraceView,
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
    /// Sends an own message again as it was: a channel message floods the identical packet; a
    /// direct message is retried (same timestamp, next attempt). The default refuses.
    fn resend(&mut self, _id: MsgId) -> Result<(), SendError> {
        Err(SendError::NotFound)
    }
    /// Sends a trace to the sender of a received direct message along the path known to it; the
    /// answer arrives as [`NodeEvent::Detail`]. The default refuses.
    fn trace(&mut self, _id: MsgId) -> Result<(), SendError> {
        Err(SendError::NotFound)
    }
    /// The path of a received message, or the repeats of a sent one, and the state of its
    /// trace. The default has none.
    fn message_detail(&self, _id: MsgId) -> Option<MsgDetail> {
        None
    }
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

    // ---- generic settings (see the notes above [`SettingId`]) -------------------------------

    /// One setting: descriptor, value in effect, and the saved value waiting for a restart.
    /// `None` (the default): this node has no such setting; hide the row.
    fn setting(&self, _id: SettingId) -> Option<SettingState> {
        None
    }
    /// Validates `value` for `id` with no side effect. The default checks it against the
    /// node's descriptor ([`SettingDesc::check`]).
    fn setting_check(&self, id: SettingId, value: &SettingValue) -> Result<(), SetError> {
        match self.setting(id) {
            Some(s) => s.desc.check(value),
            None => Err(SetError::Unavailable),
        }
    }
    /// Queues a change (or runs an action with [`SettingValue::Action`]). `Ok` means queued:
    /// the outcome arrives through [`UiNode::take_setting_result`]. The default refuses.
    fn setting_set(&mut self, _id: SettingId, _value: &SettingValue) -> Result<(), SetError> {
        Err(SetError::Unavailable)
    }
    /// Queues adding the contact with key prefix `key` to the list setting `id`; the outcome
    /// arrives through [`UiNode::take_setting_result`]. The default refuses.
    fn setting_list_add(&mut self, _id: SettingId, _key: KeyPrefix) -> Result<(), SetError> {
        Err(SetError::Unavailable)
    }
    /// Queues removing `key` from the list setting `id`, as [`UiNode::setting_list_add`].
    fn setting_list_remove(&mut self, _id: SettingId, _key: KeyPrefix) -> Result<(), SetError> {
        Err(SetError::Unavailable)
    }
    /// The outcome of the last queued change, once (`None` while it waits, or when nothing was
    /// queued). The node signals a change when one is ready.
    fn take_setting_result(&mut self) -> Option<SettingResult> {
        None
    }
    /// A counter that moves whenever a setting value (or its pending value) may have changed.
    fn settings_rev(&self) -> u32 {
        0
    }
    /// Some saved setting waits for a restart.
    fn restart_pending(&self) -> bool {
        false
    }
    /// The display preferences to apply (the default: 60 s, 100 %, wake on message).
    fn display_prefs(&self) -> DisplayPrefs {
        DisplayPrefs::default()
    }
    /// What the "System info" app shows. The node reads it now (the UI asks when the app opens
    /// and about every 5 s while it is open, never from a draw). The default (`None`) means the
    /// node has no such app, and the Apps list has no row for it.
    fn system_info(&self) -> Option<SystemInfo> {
        None
    }
    /// Lights the screen at `pct` % while the brightness editor is open; `None` goes back to the
    /// saved brightness. The default does nothing.
    fn preview_brightness(&mut self, _pct: Option<u8>) {}

    // ---- firmware update ---------------------------------------------------------------------

    /// Everything the firmware-update screens show. The UI reads it at each sync and uses it
    /// only when [`UpdateView::rev`] moved. The default (`None`) means the node has no update
    /// flow: the Apps list has no row for it.
    fn update_view(&self) -> Option<crate::update::UpdateView> {
        None
    }
    /// Asks the update flow to do something; the outcome shows in [`UiNode::update_view`]. The
    /// default refuses every command.
    fn update_cmd(&mut self, _c: crate::update::UpdateCmd) -> Result<(), crate::update::UpdateErr> {
        Err(crate::update::UpdateErr::Unavailable)
    }

    // ---- apps on the card (feature `apps`) ---------------------------------------------------

    /// A counter that moves whenever anything the methods below report may have changed, and the
    /// state of the list. The default (`None`) means the node opens no apps from a card: the Apps
    /// list has no rows for them.
    #[cfg(feature = "apps")]
    fn card_apps(&self) -> Option<(u32, CardState)> {
        None
    }
    /// The apps on the card, at most [`CARD_APPS_MAX`], by name. The default has none.
    #[cfg(feature = "apps")]
    fn for_each_card_app(&self, _f: &mut dyn FnMut(&CardApp)) {}
    /// The apps the user has allowed, also those that are not on the card. The default has none.
    #[cfg(feature = "apps")]
    fn for_each_allowed_app(&self, _f: &mut dyn FnMut(&AllowedApp)) {}
    /// Where the opening of an app is.
    #[cfg(feature = "apps")]
    fn opening(&self) -> Opening {
        Opening::None
    }
    /// Asks for something about apps; the outcome shows in the methods above and, for some, in
    /// [`UiNode::take_app_result`]. The default refuses every command.
    #[cfg(feature = "apps")]
    fn app_cmd(&mut self, _c: AppCmd) -> Result<(), AppCmdErr> {
        Err(AppCmdErr::Unsupported)
    }
    /// The outcome of a command that has one, once. Only this may be reported to the user as done.
    #[cfg(feature = "apps")]
    fn take_app_result(&mut self) -> Option<AppResult> {
        None
    }

    // ---- the files of the card ------------------------------------------------------------------

    /// The list for the last [`StorageCommand::ListFolder`], once. The default has none.
    fn take_folder(&mut self) -> Option<FolderList> {
        None
    }

    // ---- messages for apps on the card (feature `apps`) --------------------------------------

    /// The recipient behind `conv` now, to show and to confirm. `None` (the default): there is no
    /// such contact or channel, or more than one contact has the key prefix.
    #[cfg(feature = "apps")]
    fn send_target(&self, _conv: ConvId) -> Option<SendTarget> {
        None
    }
    /// Queues `text` to exactly the recipient the owner confirmed. It appears at once as Sending,
    /// marked [`Message::by_card_app`]. Right before it goes out the node looks at its live
    /// tables: if `to` is no longer exactly what they hold, the message becomes Failed and
    /// nothing is sent. [`UiNode::retry`] and [`UiNode::resend`] of a direct message check the
    /// same again. `text` is sent as it is or refused, never cut. The default refuses.
    ///
    /// # Errors
    ///
    /// As [`UiNode::send_text`]; a text with a NUL is [`SendError::Empty`].
    #[cfg(feature = "apps")]
    fn send_bound(&mut self, _to: &SendTarget, _text: &str) -> Result<MsgId, SendError> {
        Err(SendError::NotFound)
    }
    /// The ids of the oldest and the newest message kept, over all conversations; every id
    /// between them is kept too. `None` (the default) while there is none. The newest grows with
    /// each message, sent or received; the oldest moves up when the history is full, and down
    /// once, when older messages are read from the card after a start.
    #[cfg(feature = "apps")]
    fn message_range(&self) -> Option<(MsgId, MsgId)> {
        None
    }
}

/// The most apps of the card the list shows.
#[cfg(feature = "apps")]
pub const CARD_APPS_MAX: usize = 32;

#[cfg(feature = "apps")]
pub use em_appkit::{
    approval::Written,
    cfg::{AppId, Broken, Perms},
    shelf::OpenFail,
};

/// State of the list of apps on the card.
#[cfg(feature = "apps")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardState {
    /// The card is being read.
    Reading,
    /// No card in the slot.
    NoCard,
    /// The card cannot be used, or not yet; the Storage screen says why.
    Unreadable,
    /// The list is complete.
    Ready {
        /// The card has more apps than the list shows.
        more: bool,
    },
}

/// An app on the card.
#[cfg(feature = "apps")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardApp {
    /// Its id: the name of its folder.
    pub id: heapless::String<8>,
    /// Its name; empty when its `APP.CFG` cannot be read.
    pub name: heapless::String<24>,
    /// Its version, likewise.
    pub version: heapless::String<12>,
    /// Whether it can be opened.
    pub state: CardAppState,
}

/// Whether an app can be opened.
#[cfg(feature = "apps")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardAppState {
    /// Yes, after the user was asked.
    New,
    /// Yes: id, version and permissions are those of an approval. The files are compared only when
    /// the app is opened, so the user may be asked all the same.
    Allowed,
    /// Yes, after the user was asked again: the version or the permissions differ from the approval.
    Changed,
    /// No.
    Broken(Broken),
}

/// An app the user has allowed.
#[cfg(feature = "apps")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowedApp {
    /// Its id.
    pub id: heapless::String<8>,
    /// Its name when it was allowed.
    pub name: heapless::String<24>,
    /// Its version when it was allowed.
    pub version: heapless::String<12>,
    /// What it may do.
    pub perms: Perms,
    /// The first 8 bytes of its hash, for the user to compare. Never compare apps by it.
    pub fingerprint: [u8; 8],
    /// The card has an app with this id.
    pub on_card: bool,
    /// Bytes it has saved; `None` while that is not known ([`AppCmd::DataSize`]).
    pub data_bytes: Option<u32>,
}

/// What the approval pages show.
#[cfg(feature = "apps")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskInfo {
    /// The app; its state is [`CardAppState::New`] or [`CardAppState::Changed`].
    pub app: CardApp,
    /// What it asks for.
    pub perms: Perms,
    /// The first 8 bytes of its hash.
    pub fingerprint: [u8; 8],
    /// The version and permissions that were allowed before, for a changed app.
    pub before: Option<(heapless::String<12>, Perms)>,
    /// Bytes an earlier app with this id has saved; `None` when there is nothing. A new app would
    /// read them, whoever wrote it: the page asks whether to delete them (the default) or to keep
    /// them. For a changed app it says that the app can read them.
    pub saved_data: Option<u32>,
}

/// Where the opening of an app is.
#[cfg(feature = "apps")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Opening {
    /// Nothing is being opened.
    #[default]
    None,
    /// The app is being read and checked.
    Reading,
    /// The user has to decide.
    Ask(AskInfo),
    /// The decision is being carried out: saved data deleted, the approval written.
    Saving,
    /// The app did not open. Stays until the next [`AppCmd::Open`] or [`AppCmd::Cancel`].
    Failed(OpenFail),
}

/// One run of an app. The next run of the same app has another number, so that what was meant for one
/// never reaches the other.
#[cfg(feature = "apps")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppRun {
    /// The app.
    pub id: AppId,
    /// Of this run only.
    pub number: u32,
}

/// A request about apps.
#[cfg(feature = "apps")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppCmd {
    /// Read the list again.
    Rescan,
    /// Open an app of the card. Another one that runs in the background goes on until this one is about to
    /// start; it is closed and has saved before the data of this one is read. [`AppCmdErr::Busy`] for the
    /// app that runs itself: that is for [`AppCmd::Show`].
    Open(AppId),
    /// Allow the app of [`Opening::Ask`] and open it. Refused in any other state.
    Allow {
        /// Delete what an earlier app with this id has saved, before this one starts. Only for a new
        /// app with [`AskInfo::saved_data`].
        delete_data: bool,
    },
    /// Do not open the app, or forget why it did not open.
    Cancel,
    /// Stop allowing an app. Ends in [`AppResult::Revoked`]. [`AppCmdErr::Busy`] while it runs in the
    /// background.
    Revoke(AppId),
    /// Delete what an app has saved. Ends in [`AppResult::DataDeleted`]. [`AppCmdErr::Busy`] while it runs
    /// in the background: it would save it again.
    DeleteData(AppId),
    /// Find out [`AllowedApp::data_bytes`].
    DataSize(AppId),
    /// Bring the app that runs in the background back to the front. [`AppCmdErr::NotFound`] when this run
    /// is over.
    Show(AppRun),
    /// Close the app that runs in the background. [`AppCmdErr::NotFound`] when this run is over.
    Close(AppRun),
}

/// Why a command about apps was refused.
#[cfg(feature = "apps")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppCmdErr {
    /// This node opens no apps from a card.
    Unsupported,
    /// Something else is being done; try again.
    Busy,
    /// There is no such app, or nothing to allow.
    NotFound,
}

/// The outcome of a command about an app.
#[cfg(feature = "apps")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppResult {
    /// An app is not allowed any more in this run. It stays so after a restart only when the write
    /// worked: say "No longer allowed" only then.
    Revoked {
        /// The app.
        id: AppId,
        /// The slot, its revision, and whether it was written.
        write: Written,
    },
    /// What an app had saved was to be deleted.
    DataDeleted {
        /// The app.
        id: AppId,
        /// Nothing is left.
        ok: bool,
    },
    /// An app has ended, and what it changed last is not on the card. No command asks for this.
    ChangesLost,
    /// A backup did not begin: the card failed while it ended an app's save before. No command asks for
    /// this.
    BackupFailed,
    /// There was no memory for the sample tone of a new [`SettingId::AppVolume`]. The level is set all
    /// the same.
    NoSample,
    /// That tone could not be played for another reason.
    SampleFailed,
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
            pos_at_ms: Some(987_654),
        };
        let s = format!("{g:?}");
        assert_eq!(
            s,
            "GpsStatus { found: true, on: true, fix: true, sats: 9, position: <set>, alt: <set>, \
             pos_at: <set> }"
        );
        for digits in [
            "33854667",
            "33",
            "151209300",
            "151",
            "1234",
            "987654",
            "987",
        ] {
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

    #[test]
    fn setting_value_debug_never_prints_the_pin() {
        let v = SettingValue::Pin(654_321);
        let s = format!("{v:?} {v:#?}");
        assert!(!s.contains("654321") && s.contains("redacted"), "{s}");
        let st = SettingState {
            desc: SettingId::BlePin.base_desc(),
            value: SettingValue::Pin(123_456),
            pending: Some(SettingValue::Pin(654_321)),
        };
        let s = format!("{st:?}");
        assert!(!s.contains("123456") && !s.contains("654321"), "{s}");
        assert_eq!(format!("{:?}", SettingValue::Int(-7)), "Int(-7)");
    }

    #[test]
    fn every_setting_is_listed_once_with_a_descriptor() {
        let mut seen = alloc::vec::Vec::new();
        for &id in SettingId::ALL {
            assert!(!seen.contains(&id), "{id:?} twice");
            seen.push(id);
            let d = id.base_desc();
            assert_eq!(d.id, id);
            assert!(d.supported && d.reason.is_empty());
            if let SettingKind::Int(s) = d.kind {
                assert!(s.min <= s.max && s.step > 0, "{id:?}");
                for &(v, _) in s.special {
                    assert!(!(s.min..=s.max).contains(&v), "{id:?}: special in range");
                }
                for w in s.log_steps.windows(2) {
                    assert!(w[0] < w[1]);
                }
            }
            if let Some((other, _)) = d.enabled_when {
                assert_ne!(other, id);
            }
            let _ = id.page();
        }
        // The last variant is the last of ALL: a new variant must be added to the list.
        assert_eq!(SettingId::ALL.last(), Some(&SettingId::FactoryReset));
        assert_eq!(SettingId::ALL.len(), SettingId::FactoryReset as usize + 1);
        assert!(SettingId::DefaultFloodScope.base_desc().read_only);
        // Every enum option fits a picker row.
        for &id in SettingId::ALL {
            if let SettingKind::Enum(opts) = id.base_desc().kind {
                for o in opts {
                    assert!(o.desc.len() <= 45, "{id:?} {}: {}", o.label, o.desc);
                }
            }
        }
    }

    fn text(s: &str) -> SettingValue {
        SettingValue::Text(Name::try_from(s).expect("fits"))
    }

    #[test]
    fn check_applies_each_kind_rule() {
        let d = |id: SettingId| id.base_desc();
        let invalid = |r: Result<(), SetError>| matches!(r, Err(SetError::Invalid(_)));
        // Numbers: range, specials, both ends.
        let st = d(SettingId::ScreenTimeout);
        assert!(st.check(&SettingValue::Int(5)).is_ok());
        assert!(st.check(&SettingValue::Int(300)).is_ok());
        for bad in [4, 301, 0, -5, i32::MIN, i32::MAX] {
            let r = st.check(&SettingValue::Int(bad));
            assert_eq!(
                r,
                Err(SetError::Invalid(Reason::from_str_lossy(
                    "Must be 5 to 300 s"
                )))
            );
        }
        let wait = d(SettingId::FloodRetryWait);
        assert!(wait.check(&SettingValue::Int(0)).is_ok(), "Auto");
        assert!(invalid(wait.check(&SettingValue::Int(499))));
        let alert = d(SettingId::BatteryAlert);
        for ok in [0, -1, 1, 5000] {
            assert!(alert.check(&SettingValue::Int(ok)).is_ok(), "{ok}");
        }
        assert!(invalid(alert.check(&SettingValue::Int(5001))));
        assert!(invalid(alert.check(&SettingValue::Int(-2))));
        // Enum and bits.
        let e = d(SettingId::DataMessages);
        assert!(e.check(&SettingValue::Int(2)).is_ok());
        assert!(invalid(e.check(&SettingValue::Int(3))));
        let b = d(SettingId::AutoAddTypes);
        assert!(
            b.check(&SettingValue::Bits(AUTO_ADD_CHAT | AUTO_ADD_SENSOR))
                .is_ok()
        );
        assert!(b.check(&SettingValue::Bits(0)).is_ok(), "none selected");
        assert!(
            invalid(b.check(&SettingValue::Bits(1))),
            "overwrite is its own row"
        );
        // Text: empty, length, control bytes, charset.
        let n = d(SettingId::Name);
        assert!(n.check(&text("Trail Deck")).is_ok());
        assert!(n.check(&text(&"x".repeat(31))).is_ok());
        for bad in [
            "", "a:b", "[x]", "a,b", "q?", "st*r", "a\\b", "a\nb", "\u{7f}",
        ] {
            assert!(invalid(n.check(&text(bad))), "{bad:?}");
        }
        assert!(invalid(n.check(&text(&"x".repeat(32)))));
        let tz = d(SettingId::TimeZone);
        for ok in [-720, -570, 0, 345, 840] {
            assert!(tz.check(&SettingValue::Int(ok)).is_ok(), "{ok}");
        }
        for bad in [1, 20, -571, 839] {
            assert_eq!(
                tz.check(&SettingValue::Int(bad)),
                Err(SetError::Invalid(Reason::from_str_lossy(TZ_STEP_RULE))),
                "{bad}"
            );
        }
        let lat = d(SettingId::FixedLat);
        for ok in ["-33.8547", "151", ".5", "0"] {
            assert!(lat.check(&text(ok)).is_ok(), "{ok}");
        }
        for bad in ["1e5", "--1", "1.2.3", "-", "12a", " 1"] {
            assert!(invalid(lat.check(&text(bad))), "{bad}");
        }
        // PIN.
        let p = d(SettingId::BlePin);
        for ok in [0, 100_000, 999_999] {
            assert!(p.check(&SettingValue::Pin(ok)).is_ok());
        }
        for bad in [1, 99_999, 1_000_000, u32::MAX] {
            assert!(invalid(p.check(&SettingValue::Pin(bad))));
        }
        // Radio.
        let r = d(SettingId::Radio);
        let ok = RadioParams {
            freq_khz: 906_000,
            bw_hz: 250_000,
            sf: 11,
            cr: 5,
        };
        assert!(r.check(&SettingValue::Radio(ok)).is_ok());
        for bad in [
            RadioParams {
                freq_khz: 149_999,
                ..ok
            },
            RadioParams {
                freq_khz: 2_500_001,
                ..ok
            },
            RadioParams { sf: 4, ..ok },
            RadioParams { sf: 13, ..ok },
            RadioParams { cr: 9, ..ok },
            RadioParams { bw_hz: 0, ..ok },
        ] {
            assert!(invalid(r.check(&SettingValue::Radio(bad))), "{bad:?}");
        }
        // Wrong value type, actions, read-only and unsupported rows.
        assert!(invalid(n.check(&SettingValue::Int(1))));
        assert!(d(SettingId::Restart).check(&SettingValue::Action).is_ok());
        assert_eq!(
            d(SettingId::DefaultFloodScope).check(&text("x")),
            Err(SetError::Unavailable)
        );
        let off = SettingDesc {
            supported: false,
            reason: "No FEM",
            ..d(SettingId::FemRxGain)
        };
        assert_eq!(
            off.check(&SettingValue::Bool(true)),
            Err(SetError::Unavailable)
        );
        // List size.
        let l = d(SettingId::FindAllow);
        let mut keys = KeyList::new();
        for i in 0..SETTING_LIST_MAX as u8 {
            keys.push([i; 8]).expect("room");
        }
        assert!(l.check(&SettingValue::List(keys)).is_ok());
    }

    #[test]
    fn reasons_are_cut_at_a_character_boundary_and_cleaned() {
        let long = "é".repeat(40); // 80 bytes
        let r = Reason::from_str_lossy(&long);
        assert_eq!(r.as_str().len(), REASON_MAX);
        let r = Reason::from_str_lossy(&format!("a{long}"));
        assert_eq!(r.as_str().len(), REASON_MAX - 1, "never half a character");
        let r = Reason::from_bytes_lossy(b"Error:\r\nbad\xff tail");
        assert_eq!(r.as_str(), "Error:  bad");
        assert_eq!(Reason::default().as_str(), "");
        assert_eq!(format!("{}", Reason::from_str_lossy("x")), "x");
    }

    #[test]
    fn display_prefs_default_to_the_prefs_defaults() {
        let d = DisplayPrefs::default();
        assert_eq!(
            (d.screen_off_s, d.brightness_pct, d.wake_on_message),
            (60, 100, true)
        );
        assert_eq!(d.screen_off_ms(), 60_000);
    }
}
