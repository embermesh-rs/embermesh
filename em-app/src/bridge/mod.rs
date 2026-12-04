//! Firmware side of the P11 bridges: the queues between the mesh task and a bridge transport
//! task, and the [`ChannelPort`] the repeater's bridge logic talks to.
//!
//! The channels carry raw mesh packet bytes only. A transport ([`serial_run`]) frames and
//! deframes with `meshcore::bridge` and owns the wire.

pub mod serial;

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as Cs;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use meshcore::bridge::MAX_SERIAL_FRAME;
use meshcore::consts::MAX_TRANS_UNIT;

pub use serial::serial_run;

/// Longest payload a queue entry holds: `MAX_TRANS_UNIT + 1`, the longest the serial framing
/// carries.
pub const QUEUE_ITEM: usize = MAX_SERIAL_FRAME - meshcore::bridge::SERIAL_OVERHEAD;
/// Entries per direction.
pub const QUEUE_DEPTH: usize = 4;

/// One queued payload.
pub type Item = heapless::Vec<u8, QUEUE_ITEM>;

/// The link settings a transport is started with.
///
/// Same fields as `embermesh::bridge::BridgeLinkCfg` (P11 W4); the glue converts or replaces
/// this with a re-export once that type exists. The RS-232 transport reads only `baud`.
#[derive(Clone, PartialEq, Eq)]
pub struct BridgeLinkCfg {
    /// UART speed in baud.
    pub baud: u32,
    /// ESP-NOW WiFi channel.
    pub channel: u8,
    /// ESP-NOW shared secret, NUL-terminated.
    pub secret: [u8; 16],
}

impl core::fmt::Debug for BridgeLinkCfg {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // The secret never reaches a log.
        f.debug_struct("BridgeLinkCfg")
            .field("baud", &self.baud)
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

/// The queues, the config signal and the counters shared by the mesh task and one transport task.
pub struct BridgeChannels {
    /// Mesh to wire.
    pub(crate) outbound: Channel<Cs, Item, QUEUE_DEPTH>,
    /// Wire to mesh.
    pub(crate) inbound: Channel<Cs, Item, QUEUE_DEPTH>,
    /// `Some` starts or restarts the transport, `None` stops it.
    cfg: Signal<Cs, Option<BridgeLinkCfg>>,
    running: AtomicBool,
    tx_dropped: AtomicU32,
    rx_dropped: AtomicU32,
    io_errors: AtomicU32,
}

impl BridgeChannels {
    /// Empty queues, no pending config.
    pub const fn new() -> Self {
        Self {
            outbound: Channel::new(),
            inbound: Channel::new(),
            cfg: Signal::new(),
            running: AtomicBool::new(false),
            tx_dropped: AtomicU32::new(0),
            rx_dropped: AtomicU32::new(0),
            io_errors: AtomicU32::new(0),
        }
    }

    /// Asks the transport to stop (`None`) or to (re)start with `cfg`. The latest request wins.
    pub fn apply(&self, cfg: Option<&BridgeLinkCfg>) {
        self.cfg.signal(cfg.cloned());
    }

    /// Waits for the next config request. A firmware loop calls this while no transport runs,
    /// then opens the UART at the requested baud and runs [`serial_run`] (which returns the
    /// request that ended it).
    pub async fn wait_cfg(&self) -> Option<BridgeLinkCfg> {
        self.cfg.wait().await
    }

    /// Whether a transport task is currently running.
    pub fn running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Packets dropped on the way out: queue full or longer than the framing carries.
    pub fn tx_dropped(&self) -> u32 {
        self.tx_dropped.load(Ordering::Relaxed)
    }

    /// Packets dropped on the way in: queue full or longer than a mesh packet.
    pub fn rx_dropped(&self) -> u32 {
        self.rx_dropped.load(Ordering::Relaxed)
    }

    /// UART read and write errors seen.
    pub fn io_errors(&self) -> u32 {
        self.io_errors.load(Ordering::Relaxed)
    }

    pub(crate) fn set_running(&self, on: bool) {
        self.running.store(on, Ordering::Release);
    }

    pub(crate) fn count_io_error(&self) {
        self.io_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn count_rx_drop(&self) {
        self.rx_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Discards queued packets, so a restarted transport does not send stale ones.
    pub(crate) fn clear_queues(&self) {
        self.outbound.clear();
        self.inbound.clear();
    }
}

impl Default for BridgeChannels {
    fn default() -> Self {
        Self::new()
    }
}

/// The firmware's bridge channels. The transport task and the [`ChannelPort`] both use these.
pub static BRIDGE: BridgeChannels = BridgeChannels::new();

/// The mesh-task end of the channels: the shape of `embermesh::bridge::BridgePort`.
///
/// Glue (W6/W7): `impl BridgePort for ChannelPort` forwarding `apply`, `running`, `send` and
/// `recv` one to one, with `KIND = Some(BridgeKind::Rs232)`, converting the config type if it
/// is not this one.
#[derive(Clone, Copy)]
pub struct ChannelPort {
    chans: &'static BridgeChannels,
}

impl ChannelPort {
    /// A port over `chans` (normally [`BRIDGE`]).
    pub const fn new(chans: &'static BridgeChannels) -> Self {
        Self { chans }
    }

    /// Stops (`None`) or (re)starts (`Some`) the transport.
    pub fn apply(&mut self, cfg: Option<&BridgeLinkCfg>) {
        self.chans.apply(cfg);
    }

    /// Whether the transport is running.
    pub fn running(&self) -> bool {
        self.chans.running()
    }

    /// Queues `raw` for the wire without blocking. Returns false, and counts the drop, if the
    /// queue is full or `raw` is longer than the framing carries.
    pub fn send(&mut self, raw: &[u8]) -> bool {
        let queued = Item::from_slice(raw)
            .ok()
            .is_some_and(|item| self.chans.outbound.try_send(item).is_ok());
        if !queued {
            self.chans.tx_dropped.fetch_add(1, Ordering::Relaxed);
        }
        queued
    }

    /// Pops one received packet into `out` and returns its length, or `None` if there is none.
    pub fn recv(&mut self, out: &mut [u8; MAX_TRANS_UNIT]) -> Option<usize> {
        let item = self.chans.inbound.try_receive().ok()?;
        // The transport only queues payloads of at most MAX_TRANS_UNIT bytes.
        let dst = out.get_mut(..item.len())?;
        dst.copy_from_slice(&item);
        Some(item.len())
    }

    /// Packets dropped on the way out.
    pub fn tx_dropped(&self) -> u32 {
        self.chans.tx_dropped()
    }
}
