//! The UI <-> node contract: plain data types and the [`UiNode`] trait the UI drives.

/// Longest stored name, in bytes.
pub const NAME_MAX: usize = 32;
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
}
