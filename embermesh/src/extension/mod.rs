//! The contract between the repeater and an extension linked into its image.
//!
//! An extension is one type that implements [`RepeaterExt`]. The hooks that see packets only
//! queue and compute; everything that touches flash is `async`, gets an [`ExtStore`] and runs in
//! the role's save step, so nothing an extension announces leaves the node before it is stored.
//! [`NoExt`] is the build without an extension and costs nothing.
//!
//! The repeater ([`crate::roles::repeater`]) calls the hooks; its constructor
//! [`with_extension`](crate::roles::repeater::RepeaterRole::with_extension) links an extension.
//! The released images have none. An extension cannot be combined with an uplink or a bridge.
//!
//! The owner can switch an extension off (`ext off`, on the console or as a remote admin). Then
//! none of its hooks runs, not even [`RepeaterExt::before_halt`], until `ext on` and a restart. The
//! one exception is [`RepeaterExt::on_switched_off`], once, to wipe what must not stay in RAM.
//! The role does the same for one start when the node failed at too many in a row, or when it starts
//! only to take an update ([`crash`]).
//!
//! An extension's state belongs in a static of the binary, never on the stack or in a future.

pub mod crash;
pub mod overlay;
pub mod store;

use core::cell::RefCell;

/// The version whose types the hooks take, for an extension that does not depend on it itself.
pub use heapless;
use heapless::{String, Vec};
use meshcore::consts::{PATH_COUNT_MASK, PATH_SIZE_SHIFT, PUB_KEY_SIZE};
use meshcore::crypto::hmac_sha256_into;
use meshcore::identity::{GroupChannel, Identity, LocalIdentity};
use meshcore::mesh::MAX_HASH_MATCHES;
use meshcore::packet::Packet;
use meshcore::rng::Rng;
use meshcore::transport_key::TransportKey;
use zeroize::Zeroizing;

use crate::board::Board;
use crate::cli::{LOCAL_REPLY_MAX, PacketStats};
use crate::roles::repeater::flood_filter::FloodDropStats;
pub use crate::roles::repeater::{ExtHost, HostSlot, NoHost};
use crate::sign_guard;
use crate::storage::Storage;
pub use crate::uplink::broker_cli::Sender;
pub use overlay::{OutOfRange, OverlayKey, PrefsOverlay};
pub use store::{
    CommitError, ExtStore, GROUPS_MAX, GuardRead, SECTIONS_MAX, Section, SectionSource, Space,
};

/// What an extension implements. Every hook but the `async` ones must return quickly.
#[allow(async_fn_in_trait)] // Single-core executors; no `Send` bound wanted (see `Storage`).
pub trait RepeaterExt {
    /// False only for [`NoExt`]: the role leaves out its extension glue at compile time.
    const PRESENT: bool = true;

    /// Where the role keeps its own state about the extension: always [`ExtHost`]. (A build
    /// without an extension has [`NoHost`] there and so no byte of it.)
    type Host: HostSlot;

    /// How the extension's command lines start whose rest is a secret, such as `b"my key "`. The
    /// local console echoes `*` for the rest, also while the extension is off or left out of a
    /// start. The extension gets such a line in [`Self::cli`], whole. If it does not take the line,
    /// or is off, the reply is `Unknown command`: the repeater's own commands never see the line,
    /// because some of their replies repeat it.
    ///
    /// Compared byte for byte, after leading spaces and a request tag. So take in
    /// [`Self::cli`] only lines that are written exactly so, and choose a start that no command
    /// of the repeater has. A start has at least two bytes, does not begin with a space and has no
    /// `|` as its third byte: the build fails otherwise.
    const SECRET_LINES: &'static [&'static [u8]] = &[];

    /// Before the radio and the role start: read the guard record, count the boot, write it.
    ///
    /// `unclean` is how many starts in a row failed before this one, as the platform counts them:
    /// 0 after a restart that was asked for, after a power loss and after a run of a minute. From
    /// [`ROLL_BACK_AT`](crash::ROLL_BACK_AT) on, undo what changed last, but nothing that guards
    /// the node (its doc says what). From [`LEAVE_OUT_AT`](crash::LEAVE_OUT_AT) on, and in a start
    /// for an update, no hook is called, so it is always less.
    async fn early_boot<S: Storage>(&mut self, st: &mut ExtStore<'_, S>, unclean: u8);

    /// The identity and the owner's settings are loaded; timers and mesh have not started.
    /// Restore the state in place, commit what the boot changed, work out the overlay. After an
    /// error the overlay must be empty.
    async fn boot<S: Storage>(&mut self, st: &mut ExtStore<'_, S>, env: &mut ExtEnv<'_>);

    /// Push the channels whose hash is `hash`.
    fn channels(&mut self, hash: u8, out: &mut Vec<GroupChannel, MAX_HASH_MATCHES>);

    /// A decrypted group datagram on one of the extension's channels, first copy only (the role
    /// drops repeats). Copy it out and return: no cryptography here.
    fn on_group_data(&mut self, rx: &GroupRx<'_>, data: &[u8]);

    /// An advert whose signature the mesh verified, with its timestamp. That can be old: anyone
    /// can send a recorded advert again.
    ///
    /// The role calls only [`Self::on_advert`], which calls this one unless you implement it.
    fn on_node_heard(&mut self, _id: &Identity, _ts: u32) {}

    /// [`Self::on_node_heard`] with what the packet says about its way here. Implement one of the
    /// two.
    fn on_advert(&mut self, id: &Identity, rx: &AdvertRx) {
        self.on_node_heard(id, rx.ts);
    }

    /// False refuses to forward `p`. No side effects: a later rule may refuse it anyway.
    fn allow_forward(&self, p: &Packet) -> bool;

    /// The settings the extension puts in effect. Read whenever one of them is needed.
    fn overlay(&self) -> &PrefsOverlay;

    /// Offers a CLI line: the raw bytes, without leading spaces and without a request tag
    /// (`xy|`), which the role puts in front of the reply itself. The reply goes to `reply`; a
    /// remote admin gets as much of it as fits a packet
    /// ([`REMOTE_REPLY_MAX`](crate::cli::REMOTE_REPLY_MAX)). Lines that hold a secret of the
    /// repeater, and the commands the owner needs to get the node back (`ext`, `reboot`, `erase`
    /// and others), are never offered.
    fn cli(&mut self, line: &[u8], from: Sender, reply: &mut String<LOCAL_REPLY_MAX>) -> ExtCli;

    /// Once per role step: process the queued input. Not while a [`Self::persist`] is
    /// outstanding.
    fn poll(&mut self, env: &mut ExtEnv<'_>) -> ExtPoll;

    /// Milliseconds until [`Self::poll`] is wanted; `Some(0)` while committed work waits, `None`
    /// when only new input matters. The role wakes itself less often for an extension that gets
    /// nothing done, asks for one [`Self::persist`] after the other, or finds no packet buffer.
    fn next_wake(&self, now_ms: u32) -> Option<u32>;

    /// The next packet to send. Asked after [`Self::poll`], at most twice a step, and only while
    /// no [`Self::persist`] is outstanding.
    fn next_send(&mut self) -> Option<Outgoing<'_>>;

    /// What became of the last [`Outgoing`]; called exactly once for each.
    fn on_sent(&mut self, r: SendResult);

    /// Writes what is staged ([`ExtPoll::persist`], [`ExtCli::Done`]). Handles its own errors.
    async fn persist<S: Storage>(&mut self, st: &mut ExtStore<'_, S>);

    /// The last call before the node halts or restarts, after the reboot delay. Not called after
    /// a factory reset. If a [`Self::persist`] is outstanding, it runs first.
    async fn before_halt<S: Storage>(&mut self, st: &mut ExtStore<'_, S>, cause: HaltCause);

    /// The owner switched the extension off (`ext off`): wipe the secrets from RAM. The last call
    /// before the restart, and only for an extension that was running.
    ///
    /// The switch comes first: no other hook runs any more, the packets that waited are dropped,
    /// and the role has tried to store the switch. So nothing in here can stop or undo it. It
    /// gets no storage and returns nothing. A crash or a hang in here restarts the node, which
    /// then starts without the extension, unless the switch could not be stored (`ext off` then
    /// holds only until the restart, as its reply says). The files stay.
    ///
    /// Not called when a start goes without the extension ([`crash`]): none of its hooks ran in
    /// that start, so its state is still the blank. Nor after a factory reset.
    fn on_switched_off(&mut self) {}
}

/// Whether every one of [`RepeaterExt::SECRET_LINES`] can match a command, and hides all that
/// follows it. A tag is only seen in a line of five bytes, so behind a start of one byte the first
/// character of the secret would show; and a `|` as the third byte reads as the end of a tag.
pub(crate) const fn secret_lines_are_valid(lines: &[&[u8]]) -> bool {
    let mut i = 0;
    while i < lines.len() {
        if matches!(lines[i], [] | [_] | [b' ', ..] | [_, _, b'|', ..]) {
            return false;
        }
        i += 1;
    }
    true
}

/// The build without an extension: zero size, and every hook does nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoExt;

impl RepeaterExt for NoExt {
    const PRESENT: bool = false;
    type Host = NoHost;

    async fn early_boot<S: Storage>(&mut self, _st: &mut ExtStore<'_, S>, _unclean: u8) {}

    async fn boot<S: Storage>(&mut self, _st: &mut ExtStore<'_, S>, _env: &mut ExtEnv<'_>) {}

    fn channels(&mut self, _hash: u8, _out: &mut Vec<GroupChannel, MAX_HASH_MATCHES>) {}

    fn on_group_data(&mut self, _rx: &GroupRx<'_>, _data: &[u8]) {}

    fn on_node_heard(&mut self, _id: &Identity, _ts: u32) {}

    fn allow_forward(&self, _p: &Packet) -> bool {
        true
    }

    fn overlay(&self) -> &PrefsOverlay {
        &PrefsOverlay::EMPTY
    }

    fn cli(&mut self, _line: &[u8], _from: Sender, _reply: &mut String<LOCAL_REPLY_MAX>) -> ExtCli {
        ExtCli::NotMine
    }

    fn poll(&mut self, _env: &mut ExtEnv<'_>) -> ExtPoll {
        ExtPoll::default()
    }

    fn next_wake(&self, _now_ms: u32) -> Option<u32> {
        None
    }

    fn next_send(&mut self) -> Option<Outgoing<'_>> {
        None
    }

    fn on_sent(&mut self, _r: SendResult) {}

    async fn persist<S: Storage>(&mut self, _st: &mut ExtStore<'_, S>) {}

    async fn before_halt<S: Storage>(&mut self, _st: &mut ExtStore<'_, S>, _cause: HaltCause) {}
}

/// How a group datagram arrived.
#[derive(Clone, Copy, Debug)]
pub struct GroupRx<'a> {
    /// The channel that opened it.
    pub channel: &'a GroupChannel,
    /// The payload type; always `PAYLOAD_TYPE_GRP_DATA`, the role drops group texts.
    pub ty: u8,
    /// It came as a flood.
    pub flood: bool,
    /// Hops of a flood so far. 0 for a direct packet, whose sender may still be far away: see
    /// [`Self::hop_info`].
    pub hops: u8,
    /// The path bytes of the packet.
    pub path: &'a [u8],
    /// The packet's encoded path length (hash size and hop count).
    pub path_len: u8,
    /// Signal-to-noise ratio, in quarter dB.
    pub snr_q4: i8,
    /// Signal strength in dBm, if the radio reported it.
    pub rssi: Option<i16>,
    /// The role's millisecond counter (wraps).
    pub now_ms: u32,
    /// The wall clock, UNIX seconds.
    pub clock: u32,
    /// Whether `clock` comes from a trusted source.
    pub clock_trusted: bool,
}

impl GroupRx<'_> {
    /// What the packet says about its way here.
    pub const fn hop_info(&self) -> HopInfo {
        HopInfo {
            route: if self.flood {
                RouteType::Flood
            } else {
                RouteType::Direct
            },
            path_len: self.path_len,
        }
    }
}

/// How an advert arrived.
///
/// Only the first copy of an advert is reported. So whoever gets a copy here first, also a recorded
/// or altered one, decides the route, the path and the mark that are seen: all of it but `ts` is
/// unsigned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdvertRx {
    /// The timestamp in the advert. It can be old: anyone can send a recorded advert again.
    pub ts: u32,
    /// What the packet says about its way here.
    pub hop: HopInfo,
    /// It carries the mark (transport codes 0, 0) of a node that sends an advert from its memory,
    /// as when a contact is shared: the node it names need not be near, even without a hop. False
    /// proves nothing: a recorded advert can be sent again without the mark.
    pub shared: bool,
}

/// How a packet is routed. With or without a region makes no difference here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteType {
    /// Every repeater that forwards it adds itself to the path.
    Flood,
    /// Every repeater that forwards it takes itself off the path.
    Direct,
}

/// What the header of a received packet says about its way here.
///
/// It is a hint and no proof: nothing of it is signed, so whoever sends or forwards a packet can
/// write any route, hop count and hash size. The meanings below hold only if nobody lied. Nothing
/// here says that a sender *is* a neighbour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HopInfo {
    /// The route type.
    pub route: RouteType,
    /// The path length byte as received: the bytes per hop minus one in the top two bits, the
    /// number of hops in the others.
    pub path_len: u8,
}

impl HopInfo {
    /// How many repeaters forwarded a flood, if nobody lied; 0 is one heard from its sender. `None` for a direct
    /// packet, which does not say how far it has come.
    ///
    /// A direct packet reaches the extension only with an empty path. That is one from a
    /// neighbour and one that repeaters have carried to the end of its path, and the two look the
    /// same. Only one case stands out, see [`Self::hash_size`].
    pub const fn flood_hops(self) -> Option<u8> {
        match self.route {
            RouteType::Flood => Some(self.path_len & PATH_COUNT_MASK),
            RouteType::Direct => None,
        }
    }

    /// Bytes per hop in the path, 1 to 4 (4 is not in use).
    ///
    /// Forwarding keeps it, also when the path is empty in the end. MeshCore sends a packet for
    /// its neighbours with 1, so a direct packet with more was most likely sent along a path, if
    /// nobody lied: a sender can set any size. With 1 it can be either.
    pub const fn hash_size(self) -> u8 {
        (self.path_len >> PATH_SIZE_SHIFT) + 1
    }
}

/// What [`RepeaterExt::poll`] asks the role for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtPoll {
    /// Run [`RepeaterExt::persist`] before the role takes another packet from the extension.
    /// Packets it took before do not wait: they can go out before the write, or if it fails.
    pub persist: bool,
    /// [`RepeaterExt::overlay`] changed: arm the timers that depend on it again.
    pub overlay_changed: bool,
    /// Restart the node. Held back until the node has been up for two minutes, so that the owner
    /// has time for `ext off`, which cancels it.
    pub restart: Option<HaltCause>,
}

/// Why the node halts or restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaltCause {
    /// Somebody asked for this restart: `reboot`, a firmware update, or the extension on behalf
    /// of an authorised request.
    OnRequest,
    /// Anything else: power-off, low battery, a restart the platform decided on (also after a
    /// firmware upload or a phone's request for the bootloader).
    Other,
}

/// What a CLI line did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtCli {
    /// Not a command of the extension; the role handles the line.
    NotMine,
    /// Handled; the reply is written.
    Done {
        /// Run [`RepeaterExt::persist`].
        persist: bool,
        /// Restart the node once the reply is out, however short it has been up.
        restart: Option<HaltCause>,
    },
}

/// Where an [`Outgoing`] goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route<'a> {
    /// To the nodes in radio range; nobody forwards it.
    ZeroHop,
    /// Along a known path.
    Direct {
        /// The path bytes.
        path: &'a [u8],
        /// The encoded path length (hash size and hop count).
        path_len: u8,
    },
    /// To the whole mesh.
    Flood {
        /// The region to stay in; `None` is an unscoped flood.
        scope: Option<TransportKey>,
        /// Bytes per hop in the path.
        hash_size: u8,
    },
}

/// A packet to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outgoing<'a> {
    /// The finished group datagram payload (channel hash, MAC, ciphertext), 1 to 184 bytes.
    pub payload: &'a [u8],
    /// Where it goes.
    pub route: Route<'a>,
    /// Least time until it is sent; at most one hour.
    pub delay_ms: u32,
}

/// What became of an [`Outgoing`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendResult {
    /// In the transmit queue. That does not prove that it went on the air: without a radio preset
    /// the node drops it.
    Queued,
    /// Refused: the payload or the route is not valid. Sending it again does not help.
    Invalid,
    /// Three packets of the extension wait already, or no packet buffer was free; try again later.
    /// A few buffers are kept for the repeater itself.
    NoBuffer,
}

/// The repeater's packet counters since boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FwdCounters {
    /// Packets received and sent.
    pub packets: PacketStats,
    /// Floods that were not forwarded, by rule.
    pub drops: FloodDropStats,
}

/// What the node lends an extension for one [`RepeaterExt::boot`] or [`RepeaterExt::poll`].
pub struct ExtEnv<'a> {
    pub(crate) now_ms: u32,
    pub(crate) uptime_secs: u32,
    pub(crate) clock: (u32, bool),
    pub(crate) rng: &'a mut dyn Rng,
    /// Holds the private key: lent only through [`ExtEnv::identity`],
    /// [`ExtEnv::sign_reserved`] and [`ExtEnv::shared_prk`].
    pub(crate) identity: &'a LocalIdentity,
    /// Asked only when the extension wants the battery: a reading can start a measurement.
    pub(crate) board: RefCell<&'a mut dyn Board>,
    pub(crate) counters: FwdCounters,
    pub(crate) airtime: &'a dyn Fn(usize) -> u32,
}

/// [`ExtEnv::sign_reserved`] refused: the message does not start with the reserved prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotReserved;

impl core::fmt::Display for NotReserved {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("the message does not start with the reserved prefix")
    }
}

impl core::error::Error for NotReserved {}

impl core::fmt::Debug for ExtEnv<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ExtEnv")
            .field("now_ms", &self.now_ms)
            .finish_non_exhaustive()
    }
}

impl ExtEnv<'_> {
    /// The role's millisecond counter (wraps).
    pub fn now_ms(&self) -> u32 {
        self.now_ms
    }

    /// Seconds since the node started.
    pub fn uptime_secs(&self) -> u32 {
        self.uptime_secs
    }

    /// The wall clock in UNIX seconds, and whether it comes from a trusted source. A trusted time
    /// is never later than that source and the time since vouch for. In [`RepeaterExt::boot`] no
    /// source has vouched for it yet.
    pub fn clock(&self) -> (u32, bool) {
        self.clock
    }

    /// The firmware's running random number generator, for delays and the like. Nothing checks
    /// what it gives. For a nonce or anything else that must not be guessed or come twice, use
    /// [`Self::tested_rng`]; never make a long-term key with it.
    pub fn rng(&mut self) -> &mut dyn Rng {
        self.rng
    }

    /// The firmware's tested random number generator, for nonces, padding and the like.
    ///
    /// The test is this and no more: the hardware source is read in blocks of 16 bytes, and a block
    /// that repeats the one before it is never handed out. The node restarts instead. That finds
    /// a source that is stuck, not one that is merely poor. (The boards of the firmware also run a
    /// short startup test on the source before the role starts, and the first block is compared
    /// with the last one of that test.)
    ///
    /// The last block drawn stays in RAM for the comparison, so do not take from here a secret
    /// that must be wiped later. The firmware does not vouch for it as a source of long-term
    /// keys (it is no [`CryptoRng`](meshcore::rng::CryptoRng)).
    ///
    /// `None` where the platform has none, as in most host tests. Then do without what needs it;
    /// do not fall back to [`Self::rng`].
    pub fn tested_rng(&mut self) -> Option<&mut dyn Rng> {
        self.board.get_mut().tested_rng()
    }

    /// The node's public key.
    pub fn identity(&self) -> &Identity {
        self.identity.identity()
    }

    /// Battery voltage in mV; 0 when unknown.
    pub fn battery_mv(&self) -> u16 {
        self.board
            .try_borrow_mut()
            .ok()
            .and_then(|mut b| b.battery_mv())
            .unwrap_or(0)
    }

    /// The packet counters.
    pub fn counters(&self) -> FwdCounters {
        self.counters
    }

    /// How long a packet of `packet_len` bytes takes on the air with the radio settings in use.
    /// In [`RepeaterExt::boot`] the radio does not have the owner's settings yet.
    pub fn airtime_ms(&self, packet_len: usize) -> u32 {
        (self.airtime)(packet_len)
    }

    /// Signs `msg` with the node's identity key. The only way to sign bytes that start with
    /// [`RESERVED_SIGN_PREFIX`](crate::sign_guard::RESERVED_SIGN_PREFIX), and it signs no others:
    /// an extension cannot make an advert or any other message of the node.
    ///
    /// # Errors
    ///
    /// [`NotReserved`] if `msg` does not start with that prefix.
    pub fn sign_reserved(&self, msg: &[u8]) -> Result<[u8; 64], NotReserved> {
        if sign_guard::is_reserved(msg) {
            Ok(self.identity.sign(msg))
        } else {
            Err(NotReserved)
        }
    }

    /// A key this node shares with the node with the public key `peer`: the HMAC-SHA256 of their
    /// MeshCore secret (X25519) under the key `salt`, which is the extract step of HKDF. The secret
    /// itself is not handed out, because MeshCore encrypts direct messages under it.
    ///
    /// Only someone who holds the private key or the MeshCore shared secret of one of the two
    /// nodes can compute it. Besides the nodes that can be the host of a KISS modem (which may ask
    /// for the shared secret), an app that exports the private key, whoever types `get prv.key` on
    /// the console, and whoever has a backup.
    ///
    /// `salt` must start with [`RESERVED_SIGN_PREFIX`](crate::sign_guard::RESERVED_SIGN_PREFIX),
    /// go on after it and not end in a zero byte: HMAC pads a short key with zeros, so `a` and
    /// `a\0` would give the same result. Use another salt for each purpose.
    ///
    /// What an extension must do with it:
    ///
    /// - Derive the keys it uses from the result (HKDF expand), with **both public keys** in the
    ///   `info`. The result does not depend on how `peer` is written: the key with the other sign
    ///   bit, and those that differ from it by a point of small order, give the same one.
    /// - Tell the directions apart. Both nodes get the same result, so a message can be sent back
    ///   to the node that made it. Derive one key per direction, or authenticate the sender and the
    ///   receiver in each message.
    /// - Take only the answer to a fresh challenge as proof that the peer is there: the result is
    ///   always the same for the same two nodes and salt.
    /// - Wipe every copy it makes of the result. The value returned is wiped when it is dropped.
    ///   Even so, copies of it and of the shared secret can stay in unused stack memory until
    ///   something overwrites them.
    ///
    /// An identity whose private key is not clamped gets another result than its peer.
    ///
    /// Slow: about as long as checking a signature, and the role does nothing else meanwhile. Call
    /// it for at most one peer in a [`RepeaterExt::poll`], never for a list of them in
    /// [`RepeaterExt::boot`], and only for peers on a list that somebody with the right to do so
    /// has authenticated.
    ///
    /// `None` if the salt is not as above, or `peer` is not a key to use: it is not the encoding
    /// of a curve point under RFC 8032 (`y` not below the field prime counts too), has small order,
    /// or is this node's own key, with either sign bit. A key that differs from the node's own by a
    /// point of small order is not recognised as its own.
    pub fn shared_prk(
        &self,
        peer: &[u8; PUB_KEY_SIZE],
        salt: &[u8],
    ) -> Option<Zeroizing<[u8; 32]>> {
        if !sign_guard::is_reserved_and_more(salt)
            || salt.ends_with(&[0])
            || !is_canonical(peer)
            || same_y(peer, &self.identity().pub_key)
        {
            return None;
        }
        // Refuses a key that is not on the curve, and an all-zero secret. The scalar is clamped,
        // a multiple of 8 and no multiple of the group's order, so the secret is zero for the keys
        // of small order and for no others.
        let secret = self.identity.shared_secret(peer)?;
        let mut prk = Zeroizing::new([0; 32]);
        hmac_sha256_into(&mut prk[..], salt, &[secret.as_bytes()]);
        Some(prk)
    }
}

/// Whether the `y` in a compressed Edwards point is below the field prime `2^255 - 19`. The curve
/// library reduces a larger one, so that a point would have a second encoding.
fn is_canonical(key: &[u8; PUB_KEY_SIZE]) -> bool {
    let [low, middle @ .., high] = key;
    *low < 0xED || high | 0x80 != 0xFF || middle.iter().any(|&b| b != 0xFF)
}

/// Whether two compressed Edwards points are the same but for the sign: X25519 looks at `y` only.
fn same_y(a: &[u8; PUB_KEY_SIZE], b: &[u8; PUB_KEY_SIZE]) -> bool {
    a[..31] == b[..31] && a[31] | 0x80 == b[31] | 0x80
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::ram::{RamStorage, block_on};
    use crate::testkit::{FakeBoard, XorShiftRng};

    #[test]
    fn no_ext_is_zero_size_and_touches_nothing() {
        const { assert!(!NoExt::PRESENT) };
        assert_eq!(size_of::<NoExt>(), 0);
        let mut x = NoExt;
        assert_eq!(*x.overlay(), PrefsOverlay::EMPTY);

        let mut ram = RamStorage::<2, 64>::new();
        let mut rng = XorShiftRng(1);
        let id = LocalIdentity::from_seed(&[3; 32]);
        let mut board = FakeBoard {
            battery_mv: Some(3900),
            ..FakeBoard::default()
        };
        let mut env = ExtEnv {
            now_ms: 5,
            uptime_secs: 6,
            clock: (7, true),
            rng: &mut rng,
            identity: &id,
            board: RefCell::new(&mut board),
            counters: FwdCounters::default(),
            airtime: &|n| n as u32 * 2,
        };
        {
            let mut st = ExtStore::new(&mut ram);
            block_on(async {
                x.early_boot(&mut st, 0).await;
                x.boot(&mut st, &mut env).await;
                x.persist(&mut st).await;
                x.before_halt(&mut st, HaltCause::Other).await;
            });
        }
        assert_eq!((ram.ops, ram.file_count()), (0, 0));

        assert_eq!(x.poll(&mut env), ExtPoll::default());
        assert_eq!(x.next_wake(0), None);
        assert_eq!(x.next_send(), None);
        x.on_sent(SendResult::Queued);
        x.on_node_heard(id.identity(), 1);
        assert!(x.allow_forward(&Packet::default()));
        let mut found = Vec::new();
        x.channels(0, &mut found);
        assert!(found.is_empty());
        let mut reply = String::new();
        assert_eq!(x.cli(b"ver", Sender::Local, &mut reply), ExtCli::NotMine);
        assert!(reply.is_empty());
    }

    /// An extension from before `on_advert`.
    #[derive(Default)]
    struct Older(std::vec::Vec<([u8; 32], u32)>);

    impl RepeaterExt for Older {
        type Host = NoHost;
        async fn early_boot<S: Storage>(&mut self, _: &mut ExtStore<'_, S>, _: u8) {}
        async fn boot<S: Storage>(&mut self, _: &mut ExtStore<'_, S>, _: &mut ExtEnv<'_>) {}
        fn channels(&mut self, _: u8, _: &mut Vec<GroupChannel, MAX_HASH_MATCHES>) {}
        fn on_group_data(&mut self, _: &GroupRx<'_>, _: &[u8]) {}
        fn on_node_heard(&mut self, id: &Identity, ts: u32) {
            self.0.push((id.pub_key, ts));
        }
        fn allow_forward(&self, _: &Packet) -> bool {
            true
        }
        fn overlay(&self) -> &PrefsOverlay {
            &PrefsOverlay::EMPTY
        }
        fn cli(&mut self, _: &[u8], _: Sender, _: &mut String<LOCAL_REPLY_MAX>) -> ExtCli {
            ExtCli::NotMine
        }
        fn poll(&mut self, _: &mut ExtEnv<'_>) -> ExtPoll {
            ExtPoll::default()
        }
        fn next_wake(&self, _: u32) -> Option<u32> {
            None
        }
        fn next_send(&mut self) -> Option<Outgoing<'_>> {
            None
        }
        fn on_sent(&mut self, _: SendResult) {}
        async fn persist<S: Storage>(&mut self, _: &mut ExtStore<'_, S>) {}
        async fn before_halt<S: Storage>(&mut self, _: &mut ExtStore<'_, S>, _: HaltCause) {}
    }

    #[test]
    fn an_advert_reaches_an_extension_that_only_knows_on_node_heard() {
        let id = LocalIdentity::from_seed(&[3; 32]);
        let mut x = Older::default();
        let hop = HopInfo {
            route: RouteType::Flood,
            path_len: 2,
        };
        x.on_advert(
            id.identity(),
            &AdvertRx {
                ts: 77,
                hop,
                shared: true,
            },
        );
        assert_eq!(x.0, [(id.identity().pub_key, 77)]);
        x.on_switched_off();
    }

    #[test]
    fn a_secret_line_must_start_with_something() {
        assert!(secret_lines_are_valid(NoExt::SECRET_LINES));
        assert!(secret_lines_are_valid(&[b"a ", b"key load "]));
        assert!(!secret_lines_are_valid(&[b"a ", b""]));
        assert!(!secret_lines_are_valid(&[b" a "]));
        assert!(!secret_lines_are_valid(&[b"a"]));
        assert!(!secret_lines_are_valid(&[b"ab|c "]));
    }

    #[test]
    fn env_hands_out_what_the_role_gave_it() {
        let mut rng = XorShiftRng(1);
        let id = LocalIdentity::from_seed(&[3; 32]);
        let mut board = FakeBoard {
            battery_mv: Some(3900),
            ..FakeBoard::default()
        };
        let counters = FwdCounters {
            drops: FloodDropStats {
                rate: 4,
                ..FloodDropStats::default()
            },
            ..FwdCounters::default()
        };
        let mut env = ExtEnv {
            now_ms: 5,
            uptime_secs: 6,
            clock: (7, true),
            rng: &mut rng,
            identity: &id,
            board: RefCell::new(&mut board),
            counters,
            airtime: &|n| n as u32 * 2,
        };
        assert_eq!(
            (env.now_ms(), env.uptime_secs(), env.clock()),
            (5, 6, (7, true))
        );
        assert_eq!((env.battery_mv(), env.airtime_ms(100)), (3900, 200));
        assert_eq!(env.identity(), id.identity());
        assert_eq!(env.counters().drops.rate, 4);
        let mut b = [0u8; 8];
        env.rng().fill_bytes(&mut b);
        assert_ne!(b, [0; 8]);
    }

    #[test]
    fn only_reserved_messages_are_signed_and_debug_shows_no_key() {
        let mut rng = XorShiftRng(1);
        let mut board = FakeBoard::default();
        let id = LocalIdentity::from_seed(&[7; 32]);
        let env = ExtEnv {
            now_ms: 0,
            uptime_secs: 0,
            clock: (0, false),
            rng: &mut rng,
            identity: &id,
            board: RefCell::new(&mut board),
            counters: FwdCounters::default(),
            airtime: &|_| 0,
        };
        let msg = b"embermesh-fleet/status";
        let sig = env.sign_reserved(msg).unwrap();
        assert!(id.identity().verify(&sig, msg));
        for other in [
            &b""[..],
            b"embermesh-fleet",
            b"x embermesh-fleet/",
            b"hello",
        ] {
            assert_eq!(env.sign_reserved(other), Err(NotReserved));
        }
        assert_eq!(std::format!("{env:?}"), "ExtEnv { now_ms: 0, .. }");
    }

    const SALT: &[u8] = b"embermesh-fleet/test";

    /// What an extension on the node `id` gets.
    fn prk(id: &LocalIdentity, peer: &[u8; 32], salt: &[u8]) -> Option<Zeroizing<[u8; 32]>> {
        let mut board = FakeBoard::default();
        let mut rng = XorShiftRng(1);
        let env = ExtEnv {
            now_ms: 0,
            uptime_secs: 0,
            clock: (0, false),
            rng: &mut rng,
            identity: id,
            board: RefCell::new(&mut board),
            counters: FwdCounters::default(),
            airtime: &|_| 0,
        };
        env.shared_prk(peer, salt)
    }

    fn hex<const N: usize>(v: &serde_json::Value) -> [u8; N] {
        let s = v.as_str().unwrap();
        assert_eq!(s.len(), 2 * N);
        core::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
    }

    /// MeshCore's own secrets, as its C++ code computes them: an honest peer gives the HMAC of the
    /// recorded secret, and every other one is refused.
    #[test]
    fn shared_prk_is_the_hmac_of_the_recorded_secrets() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../ember-meshcore/vectors/identity.json"
        );
        let text = std::fs::read_to_string(path).expect("vectors/identity.json");
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        let (mut honest, mut refused, mut only_not_canonical) = (0, 0, 0);
        for c in doc["cases"].as_array().unwrap() {
            if c["kind"] != "ecdh" {
                continue;
            }
            let id = LocalIdentity::import(&hex::<64>(&c["input"]["prv"])).unwrap();
            let peer = hex(&c["input"]["peer"]);
            let got = prk(&id, &peer, SALT);
            let usable =
                c["input"]["peer_decodes_orlp"] == true && c["expect"]["secret_is_zero"] == false;
            if usable && is_canonical(&peer) {
                let secret: [u8; 32] = hex(&c["expect"]["secret"]);
                // The same through another HKDF.
                let (want, _) = hkdf::Hkdf::<sha2::Sha256>::extract(Some(SALT), &secret);
                let got = got.unwrap();
                assert_eq!(got[..], want[..], "{}", c["id"]);
                assert_ne!(*got, secret);
                honest += 1;
            } else {
                assert_eq!(got, None, "{}", c["id"]);
                refused += 1;
                only_not_canonical += u32::from(usable);
            }
        }
        assert_eq!((honest, refused, only_not_canonical), (16, 76, 4));
    }

    #[test]
    fn both_nodes_get_the_same_prk_and_nobody_else() {
        let [a, b, c] = [1, 2, 3].map(|n| LocalIdentity::from_seed(&[n; 32]));
        let key = |id: &LocalIdentity| id.identity().pub_key;
        let ab = prk(&a, &key(&b), SALT);
        assert!(ab.is_some());
        assert_eq!(prk(&b, &key(&a), SALT), ab);
        assert_ne!(prk(&a, &key(&c), SALT), ab);
        assert_ne!(prk(&c, &key(&b), SALT), ab);
        assert_ne!(prk(&a, &key(&b), b"embermesh-fleet/other"), ab);
        // The documented limit: the sign of the peer's key makes no difference.
        let mut other_sign = key(&b);
        other_sign[31] ^= 0x80;
        assert_eq!(prk(&a, &other_sign, SALT), ab);
        // A salt longer than a hash block works like any other.
        let long = [SALT, &[7; 100]].concat();
        let ab_long = prk(&a, &key(&b), &long);
        assert!(ab_long.is_some());
        assert_eq!(prk(&b, &key(&a), &long), ab_long);
        assert_ne!(ab_long, ab);
    }

    #[test]
    fn shared_prk_refuses_other_salts_and_keys_of_no_other_node() {
        let [a, b] = [1, 2].map(|n| LocalIdentity::from_seed(&[n; 32]));
        let peer = b.identity().pub_key;
        for salt in [
            &b""[..],
            b"embermesh-fleet",
            b"embermesh-fleet/",
            b"Embermesh-fleet/x",
            b" embermesh-fleet/x",
            b"hello",
            // HMAC would take these two for the ones without the zeros.
            b"embermesh-fleet/x\0",
            b"embermesh-fleet/\0\0",
        ] {
            assert_eq!(prk(&a, &peer, salt), None, "{salt:?}");
        }
        for salt in [&b"embermesh-fleet/x"[..], b"embermesh-fleet/\0x"] {
            assert!(prk(&a, &peer, salt).is_some(), "{salt:?}");
        }
        // The zero bytes are refused in a salt longer than a hash block too, where they would count.
        let long = [SALT, &[7; 100], &[0]].concat();
        assert_eq!(prk(&a, &peer, &long), None);

        let mut own = a.identity().pub_key;
        assert_eq!(prk(&a, &own, SALT), None);
        own[31] ^= 0x80;
        assert_eq!(prk(&a, &own, SALT), None, "the other sign");

        // Not on the curve, with either sign.
        let mut off = [0; 32];
        off[0] = 2;
        assert_eq!(prk(&a, &off, SALT), None);
        off[31] = 0x80;
        assert_eq!(prk(&a, &off, SALT), None);
    }

    /// Every `y` from the prime on, and the largest ones below it.
    #[test]
    fn y_must_be_below_the_prime() {
        let a = LocalIdentity::from_seed(&[1; 32]);
        for sign in [0x7F, 0xFF] {
            let mut key = [0xFF; 32];
            key[31] = sign;
            for low in 0..=0xFF {
                key[0] = low;
                assert_eq!(is_canonical(&key), low < 0xED, "{low:#x}");
                if low >= 0xED {
                    assert_eq!(prk(&a, &key, SALT), None, "{low:#x}");
                }
            }
            for i in 1..31 {
                let mut below = [0xFF; 32];
                below[31] = sign;
                below[i] = 0xFE;
                assert!(is_canonical(&below), "byte {i}");
            }
            assert!(is_canonical(&core::array::from_fn(|i| if i == 31 {
                sign ^ 1
            } else {
                0xFF
            })));
        }
    }
}
