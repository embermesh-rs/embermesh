//! The contract between the repeater and an extension linked into its image.
//!
//! An extension is one type that implements [`RepeaterExt`]. The hooks that see packets only
//! queue and compute; everything that touches flash is `async`, gets an [`ExtStore`] and runs in
//! the role's save step, so nothing an extension announces leaves the node before it is stored.
//! [`NoExt`] is the build without an extension and costs nothing.
//!
//! **The repeater does not call these hooks yet.** This module is the contract and its storage.
//!
//! An extension's state belongs in a static of the binary, never on the stack or in a future.

pub mod overlay;
pub mod store;

use heapless::{String, Vec};
use meshcore::identity::{GroupChannel, Identity};
use meshcore::mesh::MAX_HASH_MATCHES;
use meshcore::packet::Packet;
use meshcore::rng::Rng;
use meshcore::transport_key::TransportKey;

use crate::cli::{LOCAL_REPLY_MAX, PacketStats};
use crate::roles::repeater::flood_filter::FloodDropStats;
use crate::storage::Storage;
pub use crate::uplink::broker_cli::Sender;
pub use overlay::{OutOfRange, OverlayKey, PrefsOverlay};
pub use store::{CommitError, ExtStore, GROUPS_MAX, GuardRead, SECTIONS_MAX, Section};

/// What an extension implements. Every hook but the `async` ones must return quickly.
#[allow(async_fn_in_trait)] // Single-core executors; no `Send` bound wanted (see `Storage`).
pub trait RepeaterExt {
    /// False only for [`NoExt`]: the role leaves out its extension glue at compile time.
    const PRESENT: bool = true;

    /// Before the radio and the role start: read the guard record, count the boot, write it.
    async fn early_boot<S: Storage>(&mut self, st: &mut ExtStore<'_, S>);

    /// The identity and the owner's settings are loaded; timers and mesh have not started.
    /// Restore the state in place, commit what the boot changed, work out the overlay. After an
    /// error the overlay must be empty.
    async fn boot<S: Storage>(&mut self, st: &mut ExtStore<'_, S>, env: &mut ExtEnv<'_>);

    /// Push the channels whose hash is `hash`.
    fn channels(&mut self, hash: u8, out: &mut Vec<GroupChannel, MAX_HASH_MATCHES>);

    /// A decrypted group datagram on one of the extension's channels, first copy only (the role
    /// drops repeats). Copy it out and return: no cryptography here.
    fn on_group_data(&mut self, rx: &GroupRx<'_>, data: &[u8]);

    /// An advert whose signature the mesh verified, with its timestamp.
    fn on_node_heard(&mut self, id: &Identity, ts: u32);

    /// False refuses to forward `p`. No side effects: a later rule may refuse it anyway.
    fn allow_forward(&self, p: &Packet) -> bool;

    /// The settings the extension puts in effect.
    fn overlay(&self) -> &PrefsOverlay;

    /// Offers a CLI line (raw bytes, as typed or received). The reply goes to `reply`.
    fn cli(&mut self, line: &[u8], from: Sender, reply: &mut String<LOCAL_REPLY_MAX>) -> ExtCli;

    /// Once per role step: process the queued input.
    fn poll(&mut self, env: &mut ExtEnv<'_>) -> ExtPoll;

    /// Milliseconds until [`Self::poll`] is wanted; `Some(0)` while committed work waits, `None`
    /// when only new input matters.
    fn next_wake(&self, now_ms: u32) -> Option<u32>;

    /// The next packet to send. Asked after [`Self::poll`], and only while no
    /// [`Self::persist`] is outstanding.
    fn next_send(&mut self) -> Option<Outgoing<'_>>;

    /// What became of the last [`Outgoing`]; called exactly once for each.
    fn on_sent(&mut self, r: SendResult);

    /// Writes what is staged ([`ExtPoll::persist`], [`ExtCli::Done`]). Handles its own errors.
    async fn persist<S: Storage>(&mut self, st: &mut ExtStore<'_, S>);

    /// The last call before the node halts or restarts, after the reboot delay. Not called after
    /// a factory reset.
    async fn before_halt<S: Storage>(&mut self, st: &mut ExtStore<'_, S>, cause: HaltCause);
}

/// The build without an extension: zero size, and every hook does nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoExt;

impl RepeaterExt for NoExt {
    const PRESENT: bool = false;

    async fn early_boot<S: Storage>(&mut self, _st: &mut ExtStore<'_, S>) {}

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
    /// Hops of a flood so far. 0 for a direct packet, whose sender may still be far away.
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

/// What [`RepeaterExt::poll`] asks the role for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtPoll {
    /// Run [`RepeaterExt::persist`] before anything else of the extension's is sent.
    pub persist: bool,
    /// [`RepeaterExt::overlay`] changed: arm the timers that depend on it again.
    pub overlay_changed: bool,
    /// Restart the node.
    pub restart: Option<HaltCause>,
}

/// Why the node halts or restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaltCause {
    /// Somebody asked for this restart: `reboot`, a firmware update, or the extension on behalf
    /// of an authorised request.
    OnRequest,
    /// Anything else: power-off, low battery, a restart the platform decided on.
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
        /// Restart the node once the reply is out.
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
    /// Least time until it is sent.
    pub delay_ms: u32,
}

/// What became of an [`Outgoing`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendResult {
    /// In the transmit queue. That does not prove that it went on the air.
    Queued,
    /// Refused: the payload or the route is not valid. Sending it again does not help.
    Invalid,
    /// No packet buffer was free; try again later.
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
    now_ms: u32,
    uptime_secs: u32,
    clock: (u32, bool),
    rng: &'a mut dyn Rng,
    identity: &'a Identity,
    battery_mv: u16,
    counters: FwdCounters,
    airtime: &'a dyn Fn(usize) -> u32,
}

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

    /// The wall clock in UNIX seconds, and whether it comes from a trusted source.
    pub fn clock(&self) -> (u32, bool) {
        self.clock
    }

    /// The firmware's cryptographic random number generator.
    pub fn rng(&mut self) -> &mut dyn Rng {
        self.rng
    }

    /// The node's public key.
    pub fn identity(&self) -> &Identity {
        self.identity
    }

    /// Battery voltage in mV; 0 when unknown.
    pub fn battery_mv(&self) -> u16 {
        self.battery_mv
    }

    /// The packet counters.
    pub fn counters(&self) -> FwdCounters {
        self.counters
    }

    /// How long a packet of `packet_len` bytes takes on the air with the radio settings in use.
    pub fn airtime_ms(&self, packet_len: usize) -> u32 {
        (self.airtime)(packet_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::ram::{RamStorage, block_on};
    use crate::testkit::XorShiftRng;

    #[test]
    fn no_ext_is_zero_size_and_touches_nothing() {
        const { assert!(!NoExt::PRESENT) };
        assert_eq!(size_of::<NoExt>(), 0);
        let mut x = NoExt;
        assert_eq!(*x.overlay(), PrefsOverlay::EMPTY);

        let mut ram = RamStorage::<2, 64>::new();
        let mut rng = XorShiftRng(1);
        let id = Identity::new([3; 32]);
        let mut env = ExtEnv {
            now_ms: 5,
            uptime_secs: 6,
            clock: (7, true),
            rng: &mut rng,
            identity: &id,
            battery_mv: 3900,
            counters: FwdCounters::default(),
            airtime: &|n| n as u32 * 2,
        };
        {
            let mut st = ExtStore::new(&mut ram);
            block_on(async {
                x.early_boot(&mut st).await;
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
        x.on_node_heard(&id, 1);
        assert!(x.allow_forward(&Packet::default()));
        let mut found = Vec::new();
        x.channels(0, &mut found);
        assert!(found.is_empty());
        let mut reply = String::new();
        assert_eq!(x.cli(b"ver", Sender::Local, &mut reply), ExtCli::NotMine);
        assert!(reply.is_empty());
    }

    #[test]
    fn env_hands_out_what_the_role_gave_it() {
        let mut rng = XorShiftRng(1);
        let id = Identity::new([3; 32]);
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
            battery_mv: 3900,
            counters,
            airtime: &|n| n as u32 * 2,
        };
        assert_eq!(
            (env.now_ms(), env.uptime_secs(), env.clock()),
            (5, 6, (7, true))
        );
        assert_eq!((env.battery_mv(), env.airtime_ms(100)), (3900, 200));
        assert_eq!(env.identity().pub_key, [3; 32]);
        assert_eq!(env.counters().drops.rate, 4);
        let mut b = [0u8; 8];
        env.rng().fill_bytes(&mut b);
        assert_ne!(b, [0; 8]);
    }
}
