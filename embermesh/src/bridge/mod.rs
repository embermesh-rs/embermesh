//! The repeater's packet bridge (upstream `helpers/bridges/BridgeBase.cpp` and the bridge parts of
//! `examples/simple_repeater/MyMesh.cpp`): mesh packets copied to a wired (RS232) or ESP-NOW link
//! and packets from that link injected into the mesh.
//!
//! The pieces:
//!
//! * [`BridgePort`]: the transport, as the platform provides it. It carries raw mesh packets
//!   only (the bytes [`Packet::write_to`] writes); framing and checksums are the transport's job
//!   (`meshcore::bridge`).
//! * [`Bridge`]: the logic around a port. It keeps its own table of the packets it has seen, so
//!   a packet that came in over the bridge is never sent back over it, and a packet that went
//!   out is not taken in again.
//! * [`BridgeHook`]: what a role holds. [`Bridge`] is one; [`NoBridge`] is the build without a
//!   bridge, which costs nothing: no seen table, no code.
//! * The `bridge.*` CLI ([`BridgeHook::cli`]), with upstream's replies byte for byte.
//!
//! # Data flow
//!
//! Mesh to bridge: the repeater hands every packet it transmits (`log_tx`) or receives
//! (`log_rx`) to [`Bridge::on_mesh_packet`], which sends only those from the source
//! `bridge.source` selects. Bridge to mesh: [`Bridge::poll_inbound`], run before each mesh poll,
//! parses what the port received and queues it into the mesh `bridge.delay` ms later, as if heard
//! over the radio then.
//!
//! # Untrusted input
//!
//! Everything [`BridgePort::recv`] returns is untrusted: ESP-NOW is reachable over the air and
//! its XOR with a public default secret is not cryptography. So, before a packet is injected:
//!
//! * it must parse as a packet heard over LoRa must (no payload version above 1), and carry at
//!   least one payload byte, as upstream's bridges require;
//! * it must be new to the bridge's seen table;
//! * at most [`INJECT_BURST`] packets go in at once and [`INJECT_PER_SEC`] a second after that
//!   (a token bucket), so a flood cannot fill the mesh's transmit queue;
//! * nothing goes in while fewer than half of the mesh pool's packets are free
//!   ([`pool_reserve`]), so the radio and the node's own traffic always keep room.
//!
//! Past that, an injected packet is treated exactly as one heard over LoRa.

mod cli;
#[cfg(test)]
mod tests;

use core::fmt;

use core::marker::PhantomData;

use heapless::String;
use meshcore::consts::{MAX_TRANS_UNIT, PAYLOAD_VER_1, PH_VER_MASK, PH_VER_SHIFT};
use meshcore::mesh::Mesh;
use meshcore::packet::Packet;
use meshcore::radio::Radio;
use meshcore::tables::SeenTable;

use crate::effects::Effects;
use crate::prefs::json::{ServerJson, ServerJsonOpts};
use crate::prefs::{NodePrefs, cstr_bytes};

pub(crate) use cli::command;

/// Longest raw mesh packet a port carries.
pub const MAX_BRIDGE_RAW: usize = MAX_TRANS_UNIT;

/// Injection stops while fewer than this many packets of a pool of `pool` are free: half of it
/// (at least 2), keeping room for the radio and the node's own traffic however long
/// `bridge.delay` holds injected packets. Upstream takes the last free packet.
pub const fn pool_reserve(pool: usize) -> usize {
    let half = pool / 2;
    if half < 2 { 2 } else { half }
}

/// Packets injected a second, on average, at most (the token bucket's rate).
pub const INJECT_PER_SEC: u32 = 8;
/// Packets injected back to back at most (the token bucket's size).
pub const INJECT_BURST: u32 = 8;
/// What one injected packet costs in the bucket, in milliseconds of refill.
const INJECT_COST_MS: u32 = 1000 / INJECT_PER_SEC;
/// The bucket's depth in milliseconds of refill.
const INJECT_DEPTH_MS: u32 = INJECT_COST_MS * INJECT_BURST;

/// A token bucket kept as the time it still owes: zero (as built) is a full bucket, so the bridge
/// stays all zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct InjectLimit {
    /// Milliseconds of refill until the bucket is full again.
    debt_ms: u32,
    /// When the debt was last brought up to date.
    last_ms: u32,
}

impl InjectLimit {
    const fn new() -> Self {
        Self {
            debt_ms: 0,
            last_ms: 0,
        }
    }

    /// Takes one token at `now_ms`; false if the bucket is empty.
    fn take(&mut self, now_ms: u32) -> bool {
        let elapsed = now_ms.wrapping_sub(self.last_ms);
        // A clock that steps back (wrapping) reads as a long gap: the bucket refills.
        self.debt_ms = self.debt_ms.saturating_sub(elapsed);
        self.last_ms = now_ms;
        if self.debt_ms + INJECT_COST_MS > INJECT_DEPTH_MS {
            return false;
        }
        self.debt_ms += INJECT_COST_MS;
        true
    }
}

/// Whether `pkt` is a packet the mesh's radio receive path would take: its payload version is
/// one the mesh speaks (`Dispatcher::checkRecv`). `Packet::read_from` has already required at
/// least one payload byte, as upstream's bridges' `readFrom`.
fn acceptable(pkt: &Packet) -> bool {
    // Written as the radio path's `> PAYLOAD_VER_1` check (version 1 is 0 today).
    let version = (pkt.header >> PH_VER_SHIFT) & PH_VER_MASK;
    !(version > PAYLOAD_VER_1)
}

/// The transport of a bridge build.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BridgeKind {
    /// A 3.3 V UART (upstream `RS232Bridge`).
    Rs232,
    /// ESP-NOW broadcast (upstream `ESPNowBridge`).
    EspNow,
}

impl BridgeKind {
    /// The name `get bridge.type` prints.
    pub const fn type_name(self) -> &'static str {
        match self {
            Self::Rs232 => "rs232",
            Self::EspNow => "espnow",
        }
    }

    /// The bits the repeater sets in the features byte of its basic anonymous reply: `0x01` is a
    /// bridge, `0x02` its type is ESP-NOW.
    pub const fn feature_bits(self) -> u8 {
        match self {
            Self::Rs232 => 0x01,
            Self::EspNow => 0x03,
        }
    }
}

/// What a port needs to (re)start its link, taken from the prefs.
#[derive(Clone, PartialEq, Eq)]
pub struct BridgeLinkCfg {
    /// UART baud rate (RS232).
    pub baud: u32,
    /// WiFi channel (ESP-NOW).
    pub channel: u8,
    /// The ESP-NOW XOR key, NUL-terminated; see [`secret`](Self::secret).
    pub secret: [u8; 16],
}

impl BridgeLinkCfg {
    /// The link settings in `p`.
    pub fn from_prefs(p: &NodePrefs) -> Self {
        Self {
            baud: p.bridge_baud,
            channel: p.bridge_channel,
            secret: p.bridge_secret,
        }
    }

    /// The key bytes: the secret up to its first NUL, as upstream's `strlen` reads it. Empty
    /// means no XOR.
    pub fn secret(&self) -> &[u8] {
        cstr_bytes(&self.secret)
    }
}

impl fmt::Debug for BridgeLinkCfg {
    /// Leaves the secret out.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeLinkCfg")
            .field("baud", &self.baud)
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

/// The platform's bridge transport. Every method is cheap and never blocks.
pub trait BridgePort {
    /// The transport, `None` for [`NoBridge`].
    const KIND: Option<BridgeKind>;
    /// `Some` (re)starts the link with `cfg`; `None` stops it.
    fn apply(&mut self, cfg: Option<&BridgeLinkCfg>);
    /// Whether the link runs (upstream `isRunning`).
    fn running(&self) -> bool;
    /// Queues one raw mesh packet for the link; false means it was dropped.
    fn send(&mut self, raw: &[u8]) -> bool;
    /// One raw mesh packet the link received with a good checksum, copied to `out`; its length.
    fn recv(&mut self, out: &mut [u8; MAX_BRIDGE_RAW]) -> Option<usize>;
}

/// No bridge: the builds without one. As a [`BridgeHook`] it compiles every bridge call out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoBridge;

impl BridgePort for NoBridge {
    const KIND: Option<BridgeKind> = None;
    fn apply(&mut self, _cfg: Option<&BridgeLinkCfg>) {}
    fn running(&self) -> bool {
        false
    }
    fn send(&mut self, _raw: &[u8]) -> bool {
        false
    }
    fn recv(&mut self, _out: &mut [u8; MAX_BRIDGE_RAW]) -> Option<usize> {
        None
    }
}

/// Where a mesh packet came from: the repeater sent it (`logTx`) or heard it (`logRx`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BridgeSrc {
    /// Transmitted by this node.
    Tx,
    /// Received by this node.
    Rx,
}

impl BridgeSrc {
    /// The source `bridge_pkt_src` selects: 0 is `logTx`, 1 is `logRx`, anything else neither.
    const fn selected(pkt_src: u8) -> Option<Self> {
        match pkt_src {
            0 => Some(Self::Tx),
            1 => Some(Self::Rx),
            _ => None,
        }
    }
}

/// What a bridge has done since boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeStats {
    /// Packets handed to the port.
    pub sent: u32,
    /// Packets the port refused (its queue was full).
    pub send_dropped: u32,
    /// Packets queued into the mesh.
    pub injected: u32,
    /// Received packets that did not parse.
    pub rx_invalid: u32,
    /// Received packets the bridge had already seen.
    pub rx_duplicate: u32,
    /// Received packets dropped for want of free packets in the mesh pool, over the injection
    /// rate, or while stopped.
    pub rx_dropped: u32,
}

/// The bridge logic around a port `P`.
pub struct Bridge<P: BridgePort> {
    port: P,
    /// The packets sent to or taken from the bridge (upstream's `_seen_packets`).
    seen: SeenTable,
    stats: BridgeStats,
    /// Whether the link was last asked to run. The port's own `running` follows a request only
    /// once its transport has acted on it, so the CLI's state changes compare against this.
    wanted: bool,
    limit: InjectLimit,
}

impl<P: BridgePort + fmt::Debug> fmt::Debug for Bridge<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bridge")
            .field("port", &self.port)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl<P: BridgePort> Bridge<P> {
    /// A bridge over `port` with an empty seen table. All zero but for what `port` holds, so a
    /// role holding it can live in `.bss`.
    pub const fn new(port: P) -> Self {
        Self {
            port,
            seen: SeenTable::new(),
            stats: BridgeStats {
                sent: 0,
                send_dropped: 0,
                injected: 0,
                rx_invalid: 0,
                rx_duplicate: 0,
                rx_dropped: 0,
            },
            wanted: false,
            limit: InjectLimit::new(),
        }
    }

    /// Whether the link was last asked to run (by the prefs at boot or a `bridge.*` command).
    pub fn wanted(&self) -> bool {
        self.wanted
    }

    /// The port.
    pub fn port(&self) -> &P {
        &self.port
    }

    /// The port, mutably.
    pub fn port_mut(&mut self) -> &mut P {
        &mut self.port
    }

    /// The counters.
    pub fn stats(&self) -> &BridgeStats {
        &self.stats
    }

    /// A packet the mesh sent (`Tx`) or received (`Rx`): sent over the bridge if `src` is the one
    /// `bridge.source` selects, the bridge runs and it has not seen the packet
    /// (`MyMesh::logTx`, `logRx` and the bridges' `sendPacket`).
    pub fn on_mesh_packet(&mut self, pkt: &Packet, src: BridgeSrc, prefs: &NodePrefs) {
        if BridgeSrc::selected(prefs.bridge_pkt_src) != Some(src) || !self.port.running() {
            return;
        }
        if self.seen.was_seen(pkt) {
            return;
        }
        self.seen.mark_seen(pkt);
        let mut raw = [0u8; MAX_BRIDGE_RAW];
        let n = pkt.write_to(&mut raw);
        if self.port.send(&raw[..n]) {
            self.stats.sent = self.stats.sent.wrapping_add(1);
        } else {
            self.stats.send_dropped = self.stats.send_dropped.wrapping_add(1);
        }
    }

    /// Takes everything the port received: a packet that parses as one heard over LoRa, is new
    /// to the bridge, fits the injection rate and finds room in the pool is queued into `mesh` at
    /// `now_ms + bridge.delay` (`BridgeBase::handleReceivedPacket`). Run it before the mesh poll.
    pub fn poll_inbound<R: Radio, const POOL: usize>(
        &mut self,
        mesh: &mut Mesh<R, POOL>,
        prefs: &NodePrefs,
        now_ms: u32,
    ) {
        self.poll_inbound_with(mesh, prefs, now_ms, &mut |_| {});
    }

    /// [`poll_inbound`](Self::poll_inbound), telling `queued` about each packet that was queued
    /// (the repeater's dead-pair filter hears replies that come in over the bridge).
    pub fn poll_inbound_with<R: Radio, const POOL: usize>(
        &mut self,
        mesh: &mut Mesh<R, POOL>,
        prefs: &NodePrefs,
        now_ms: u32,
        queued: &mut dyn FnMut(&Packet),
    ) {
        let mut raw = [0u8; MAX_BRIDGE_RAW];
        while let Some(n) = self.port.recv(&mut raw) {
            // Checked before the seen table, so a packet dropped here can come in again later.
            if !self.port.running() || mesh.dispatcher().pool().free_count() < pool_reserve(POOL) {
                self.stats.rx_dropped = self.stats.rx_dropped.wrapping_add(1);
                continue;
            }
            let mut pkt = Packet::new();
            if raw.get(..n).is_none_or(|b| pkt.read_from(b).is_err()) || !acceptable(&pkt) {
                self.stats.rx_invalid = self.stats.rx_invalid.wrapping_add(1);
                continue;
            }
            if self.seen.was_seen(&pkt) {
                self.stats.rx_duplicate = self.stats.rx_duplicate.wrapping_add(1);
                continue;
            }
            // Duplicates cost nothing; a packet over the rate is not remembered, so it can come
            // in again later.
            if !self.limit.take(now_ms) {
                self.stats.rx_dropped = self.stats.rx_dropped.wrapping_add(1);
                continue;
            }
            self.seen.mark_seen(&pkt);
            let at = now_ms.wrapping_add(u32::from(prefs.bridge_delay));
            if mesh.queue_inbound(&pkt, at).is_ok() {
                queued(&pkt);
                self.stats.injected = self.stats.injected.wrapping_add(1);
            } else {
                self.stats.rx_dropped = self.stats.rx_dropped.wrapping_add(1);
            }
        }
    }

    /// Starts the link if `bridge.enabled` is on and stops it otherwise (boot: upstream's
    /// `if (_prefs.bridge_enabled) bridge.begin()`).
    pub fn apply(&mut self, prefs: &NodePrefs) {
        self.request(prefs.bridge_enabled != 0, prefs);
    }

    /// Asks the port to run (`on`, with the settings in `prefs`) or to stop, and remembers it.
    fn request(&mut self, on: bool, prefs: &NodePrefs) {
        self.wanted = on;
        if on {
            self.port.apply(Some(&BridgeLinkCfg::from_prefs(prefs)));
        } else {
            self.port.apply(None);
        }
    }

    /// `setBridgeState`: starts or stops the link, unless it was already asked to. Compared with
    /// the last request, not the port's state, which follows a request only once the transport
    /// has acted on it (a quick `off` then `on` must not be lost).
    fn set_state(&mut self, on: bool, prefs: &NodePrefs) {
        if on != self.wanted {
            self.request(on, prefs);
        }
    }

    /// `restartBridge`: restarts the link with the current settings if it is meant to run (also
    /// when it is not up yet, or the radio refused the last settings).
    fn restart(&mut self, prefs: &NodePrefs) {
        if self.wanted {
            self.request(true, prefs);
        }
    }

    /// Runs a `bridge.*` command (`line` without a request tag, for example `set bridge.delay
    /// 250`): the reply in `reply`, `None` if the line is not one this build answers. A change
    /// asks for [`SaveMask::PREFS`](crate::effects::SaveMask::PREFS).
    pub fn cli<const N: usize>(
        &mut self,
        line: &[u8],
        prefs: &mut NodePrefs,
        reply: &mut String<N>,
    ) -> Option<Effects> {
        cli::run(self, line, prefs, reply)
    }
}

/// The boot console warning of an ESP-NOW bridge that starts with upstream's public default
/// secret: anyone in WiFi range can then inject packets into the mesh. `None` otherwise.
pub(crate) fn boot_warning(kind: Option<BridgeKind>, prefs: &NodePrefs) -> Option<&'static [u8]> {
    (kind == Some(BridgeKind::EspNow)
        && prefs.bridge_enabled != 0
        && cstr_bytes(&prefs.bridge_secret) == crate::prefs::BRIDGE_DEFAULT_SECRET.as_bytes())
    .then_some(
        b"WARNING: the ESP-NOW bridge uses the default secret; change it with: set bridge.secret <new>\r\n"
            .as_slice(),
    )
}

/// What a role holds for its bridge: a [`Bridge`], or [`NoBridge`] for none. The role skips its
/// bridge glue at compile time when [`KIND`](Self::KIND) is `None`.
pub trait BridgeHook {
    /// The transport, `None` for [`NoBridge`].
    const KIND: Option<BridgeKind>;
    /// The bits of the repeater's features byte ([`BridgeKind::feature_bits`], 0 for none).
    const FEATURE_BITS: u8 = match Self::KIND {
        Some(k) => k.feature_bits(),
        None => 0,
    };
    /// See [`Bridge::on_mesh_packet`].
    fn on_mesh_packet(&mut self, pkt: &Packet, src: BridgeSrc, prefs: &NodePrefs);
    /// See [`Bridge::poll_inbound`].
    fn poll_inbound<R: Radio, const POOL: usize>(
        &mut self,
        mesh: &mut Mesh<R, POOL>,
        prefs: &NodePrefs,
        now_ms: u32,
    ) {
        self.poll_inbound_with(mesh, prefs, now_ms, &mut |_| {});
    }
    /// See [`Bridge::poll_inbound_with`].
    fn poll_inbound_with<R: Radio, const POOL: usize>(
        &mut self,
        mesh: &mut Mesh<R, POOL>,
        prefs: &NodePrefs,
        now_ms: u32,
        queued: &mut dyn FnMut(&Packet),
    );
    /// See [`Bridge::apply`].
    fn apply(&mut self, prefs: &NodePrefs);
    /// See [`Bridge::cli`].
    fn cli<const N: usize>(
        &mut self,
        line: &[u8],
        prefs: &mut NodePrefs,
        reply: &mut String<N>,
    ) -> Option<Effects>;
    /// Whether the link runs. A running bridge keeps the node out of power-save sleep, as
    /// upstream's `hasPendingWork`.
    fn running(&self) -> bool;
}

impl<P: BridgePort> BridgeHook for Bridge<P> {
    const KIND: Option<BridgeKind> = P::KIND;
    fn on_mesh_packet(&mut self, pkt: &Packet, src: BridgeSrc, prefs: &NodePrefs) {
        Bridge::on_mesh_packet(self, pkt, src, prefs);
    }
    fn poll_inbound_with<R: Radio, const POOL: usize>(
        &mut self,
        mesh: &mut Mesh<R, POOL>,
        prefs: &NodePrefs,
        now_ms: u32,
        queued: &mut dyn FnMut(&Packet),
    ) {
        Bridge::poll_inbound_with(self, mesh, prefs, now_ms, queued);
    }
    fn apply(&mut self, prefs: &NodePrefs) {
        Bridge::apply(self, prefs);
    }
    fn cli<const N: usize>(
        &mut self,
        line: &[u8],
        prefs: &mut NodePrefs,
        reply: &mut String<N>,
    ) -> Option<Effects> {
        Bridge::cli(self, line, prefs, reply)
    }
    fn running(&self) -> bool {
        self.port.running()
    }
}

impl BridgeHook for NoBridge {
    const KIND: Option<BridgeKind> = None;
    fn on_mesh_packet(&mut self, _pkt: &Packet, _src: BridgeSrc, _prefs: &NodePrefs) {}
    fn poll_inbound_with<R: Radio, const POOL: usize>(
        &mut self,
        _mesh: &mut Mesh<R, POOL>,
        _prefs: &NodePrefs,
        _now_ms: u32,
        _queued: &mut dyn FnMut(&Packet),
    ) {
    }
    fn apply(&mut self, _prefs: &NodePrefs) {}
    fn cli<const N: usize>(
        &mut self,
        _line: &[u8],
        _prefs: &mut NodePrefs,
        _reply: &mut String<N>,
    ) -> Option<Effects> {
        None
    }
    fn running(&self) -> bool {
        false
    }
}

/// The `prefs.json` options of a role with bridge hook `B`: upstream's `bridge` object only when
/// it has a bridge, so every other build writes ZephCore's bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeJson<B>(PhantomData<B>);

impl<B: BridgeHook> ServerJsonOpts for BridgeJson<B> {
    const OPTS: ServerJson = ServerJson {
        bridge: B::KIND.is_some(),
    };
}
