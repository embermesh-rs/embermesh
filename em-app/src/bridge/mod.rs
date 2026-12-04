//! Firmware side of the repeater's bridges: the queues between the mesh task and a bridge
//! transport task, and the ports the repeater's bridge logic talks to.
//!
//! The channels carry raw mesh packet bytes only. A transport ([`serial_run`] for a UART, the
//! ESP-NOW task of `fw-esp` with the helpers in [`espnow`]) frames and deframes with
//! `meshcore::bridge` and owns the wire.
//!
//! The ports implement `embermesh::bridge::BridgePort`: [`ChannelPort`] over any
//! [`BridgeChannels`], and the zero-sized [`Rs232Port`] and [`EspNowPort`] over [`BRIDGE`], which
//! keep the firmware's role static all zero (so it stays in `.bss`).

pub mod espnow;
pub mod serial;

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex as Cs;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embermesh::bridge::{BridgeKind, BridgePort, MAX_BRIDGE_RAW};
use meshcore::bridge::MAX_SERIAL_FRAME;

pub use serial::serial_run;

/// The link settings a transport is started with: the repeater's own type, so a port forwards it
/// unchanged. The RS-232 transport reads only `baud`, ESP-NOW `channel` and `secret`.
pub use embermesh::bridge::BridgeLinkCfg;

/// Longest payload a queue entry holds: `MAX_TRANS_UNIT + 1`, the longest the serial framing
/// carries.
pub const QUEUE_ITEM: usize = MAX_SERIAL_FRAME - meshcore::bridge::SERIAL_OVERHEAD;
/// Entries per direction.
pub const QUEUE_DEPTH: usize = 4;

/// One queued payload.
pub type Item = heapless::Vec<u8, QUEUE_ITEM>;

/// The queues, the config signal and the counters shared by the mesh task and one transport task.
///
/// The mesh side goes through a port ([`ChannelPort`]); a transport task uses the methods marked
/// "transport side" below.
pub struct BridgeChannels {
    /// Mesh to wire.
    outbound: Channel<Cs, Item, QUEUE_DEPTH>,
    /// Wire to mesh.
    inbound: Channel<Cs, Item, QUEUE_DEPTH>,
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

    /// Transport side: waits for the next config request. A firmware loop calls this while no
    /// transport runs, then opens its link and runs it until the next request (for a UART,
    /// [`serial_run`], which returns the request that ended it).
    pub async fn wait_cfg(&self) -> Option<BridgeLinkCfg> {
        self.cfg.wait().await
    }

    /// Whether a transport task is currently running.
    pub fn running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Packets dropped on the way out: queue full, longer than the framing carries, or (ESP-NOW)
    /// longer than a frame holds.
    pub fn tx_dropped(&self) -> u32 {
        self.tx_dropped.load(Ordering::Relaxed)
    }

    /// Packets dropped on the way in: queue full or longer than a mesh packet.
    pub fn rx_dropped(&self) -> u32 {
        self.rx_dropped.load(Ordering::Relaxed)
    }

    /// Link read and write errors seen.
    pub fn io_errors(&self) -> u32 {
        self.io_errors.load(Ordering::Relaxed)
    }

    /// Transport side: marks the link up (true) or down (false). Going down also empties both
    /// queues, so a restarted link does not send or inject stale packets.
    pub fn set_running(&self, on: bool) {
        self.running.store(on, Ordering::Release);
        if !on {
            self.clear_queues();
        }
    }

    /// Transport side: counts a read or write error of the link.
    pub fn count_io_error(&self) {
        self.io_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Transport side: counts a received packet that was dropped.
    pub fn count_rx_drop(&self) {
        self.rx_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Transport side: counts an outgoing packet that was dropped.
    pub fn count_tx_drop(&self) {
        self.tx_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Transport side: waits for the next packet to send.
    pub async fn next_outbound(&self) -> Item {
        self.outbound.receive().await
    }

    /// Transport side: queues one received packet (a checked, unframed payload) for the mesh and
    /// calls `wake` (the firmware raises the bridge event there). An empty payload is ignored; a
    /// payload longer than a mesh packet, or a full queue, drops it and counts the drop. Returns
    /// whether it was queued.
    pub fn push_inbound(&self, raw: &[u8], wake: impl FnOnce()) -> bool {
        if raw.is_empty() {
            return false;
        }
        let queued = raw.len() <= MAX_BRIDGE_RAW
            && Item::from_slice(raw)
                .ok()
                .is_some_and(|item| self.inbound.try_send(item).is_ok());
        if queued {
            wake();
        } else {
            self.count_rx_drop();
        }
        queued
    }

    /// Discards queued packets.
    fn clear_queues(&self) {
        self.outbound.clear();
        self.inbound.clear();
    }

    /// Mesh side: queues `raw` for the link without blocking; false (counted) if the queue is full
    /// or `raw` is longer than the framing carries.
    fn send(&self, raw: &[u8]) -> bool {
        let queued = Item::from_slice(raw)
            .ok()
            .is_some_and(|item| self.outbound.try_send(item).is_ok());
        if !queued {
            self.count_tx_drop();
        }
        queued
    }

    /// Mesh side: pops one received packet into `out`; its length.
    fn recv(&self, out: &mut [u8; MAX_BRIDGE_RAW]) -> Option<usize> {
        let item = self.inbound.try_receive().ok()?;
        // The transport only queues payloads of at most MAX_BRIDGE_RAW bytes.
        let dst = out.get_mut(..item.len())?;
        dst.copy_from_slice(&item);
        Some(item.len())
    }
}

impl Default for BridgeChannels {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for BridgeChannels {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BridgeChannels")
            .field("running", &self.running())
            .field("tx_dropped", &self.tx_dropped())
            .field("rx_dropped", &self.rx_dropped())
            .field("io_errors", &self.io_errors())
            .finish_non_exhaustive()
    }
}

/// The firmware's bridge channels. The transport task and the ports both use these.
pub static BRIDGE: BridgeChannels = BridgeChannels::new();

/// The mesh-task end of some [`BridgeChannels`], as an RS-232 port. The firmware uses the
/// zero-sized [`Rs232Port`] or [`EspNowPort`] instead, which name [`BRIDGE`] without holding a
/// reference.
#[derive(Clone, Copy, Debug)]
pub struct ChannelPort {
    chans: &'static BridgeChannels,
}

impl ChannelPort {
    /// A port over `chans` (normally [`BRIDGE`]).
    pub const fn new(chans: &'static BridgeChannels) -> Self {
        Self { chans }
    }

    /// Packets dropped on the way out.
    pub fn tx_dropped(&self) -> u32 {
        self.chans.tx_dropped()
    }
}

impl BridgePort for ChannelPort {
    const KIND: Option<BridgeKind> = Some(BridgeKind::Rs232);

    fn apply(&mut self, cfg: Option<&BridgeLinkCfg>) {
        self.chans.apply(cfg);
    }

    fn running(&self) -> bool {
        self.chans.running()
    }

    fn send(&mut self, raw: &[u8]) -> bool {
        self.chans.send(raw)
    }

    fn recv(&mut self, out: &mut [u8; MAX_BRIDGE_RAW]) -> Option<usize> {
        self.chans.recv(out)
    }
}

/// Declares a zero-sized port over [`BRIDGE`] of one [`BridgeKind`].
macro_rules! static_port {
    ($(#[$doc:meta])* $name:ident, $kind:expr) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct $name;

        impl BridgePort for $name {
            const KIND: Option<BridgeKind> = Some($kind);

            fn apply(&mut self, cfg: Option<&BridgeLinkCfg>) {
                BRIDGE.apply(cfg);
            }

            fn running(&self) -> bool {
                BRIDGE.running()
            }

            fn send(&mut self, raw: &[u8]) -> bool {
                BRIDGE.send(raw)
            }

            fn recv(&mut self, out: &mut [u8; MAX_BRIDGE_RAW]) -> Option<usize> {
                BRIDGE.recv(out)
            }
        }
    };
}

static_port!(
    /// The RS-232 (UART) bridge port of the firmware: [`BRIDGE`], served by [`serial_run`].
    Rs232Port,
    BridgeKind::Rs232
);

static_port!(
    /// The ESP-NOW bridge port of the firmware: [`BRIDGE`], served by `fw-esp`'s ESP-NOW task.
    EspNowPort,
    BridgeKind::EspNow
);

#[cfg(test)]
mod tests {
    use std::boxed::Box;

    use super::*;

    #[test]
    fn static_ports_are_zero_sized_and_typed() {
        assert_eq!(size_of::<Rs232Port>(), 0);
        assert_eq!(size_of::<EspNowPort>(), 0);
        assert_eq!(Rs232Port::KIND, Some(BridgeKind::Rs232));
        assert_eq!(EspNowPort::KIND, Some(BridgeKind::EspNow));
        assert_eq!(ChannelPort::KIND, Some(BridgeKind::Rs232));
    }

    #[test]
    fn push_inbound_queues_wakes_and_counts() {
        let chans: &'static BridgeChannels = Box::leak(Box::new(BridgeChannels::new()));
        let mut woke = 0;
        assert!(!chans.push_inbound(&[], || woke += 1));
        assert_eq!((woke, chans.rx_dropped()), (0, 0));
        assert!(!chans.push_inbound(&[0; MAX_BRIDGE_RAW + 1], || woke += 1));
        assert_eq!((woke, chans.rx_dropped()), (0, 1));
        for i in 0..QUEUE_DEPTH {
            assert!(chans.push_inbound(&[i as u8; 3], || woke += 1));
        }
        assert!(!chans.push_inbound(&[9], || woke += 1));
        assert_eq!((woke, chans.rx_dropped()), (QUEUE_DEPTH, 2));
        let mut port = ChannelPort::new(chans);
        let mut out = [0u8; MAX_BRIDGE_RAW];
        assert_eq!(port.recv(&mut out), Some(3));
        assert_eq!(&out[..3], &[0; 3]);
    }

    #[test]
    fn going_down_clears_both_queues() {
        let chans: &'static BridgeChannels = Box::leak(Box::new(BridgeChannels::new()));
        let mut port = ChannelPort::new(chans);
        chans.set_running(true);
        assert!(port.running());
        assert!(port.send(&[1, 2]));
        assert!(chans.push_inbound(&[3], || {}));
        chans.set_running(false);
        assert!(!port.running());
        let mut out = [0u8; MAX_BRIDGE_RAW];
        assert!(port.recv(&mut out).is_none());
        // The outbound queue is empty again: four more fit.
        for _ in 0..QUEUE_DEPTH {
            assert!(port.send(&[1]));
        }
        assert!(!port.send(&[1]));
        assert_eq!(port.tx_dropped(), 1);
    }

    #[test]
    fn apply_reaches_the_transport_and_latest_wins() {
        let chans: &'static BridgeChannels = Box::leak(Box::new(BridgeChannels::new()));
        let mut port = ChannelPort::new(chans);
        let a = BridgeLinkCfg {
            baud: 9600,
            channel: 1,
            secret: [0; 16],
        };
        let b = BridgeLinkCfg {
            baud: 57_600,
            ..a.clone()
        };
        port.apply(Some(&a));
        port.apply(Some(&b));
        assert_eq!(embassy_futures::block_on(chans.wait_cfg()), Some(b));
        port.apply(None);
        assert_eq!(embassy_futures::block_on(chans.wait_cfg()), None);
    }
}
