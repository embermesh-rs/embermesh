//! The shared radio channel: directed links, airtime, half-duplex, collisions and loss.
//!
//! Everything is deterministic: node and link iteration is ordered, and the only randomness is
//! the seeded [`SimRng`] used for Bernoulli loss and for payload corruption
//! ([`Medium::set_corrupt`]).
//!
//! A corrupted frame behaves as on a real radio whose payload CRC failed: it counts as a receive
//! error and never reaches the receive queue. A radio with damaged-frame capture on keeps it in
//! a one-frame side slot instead ([`RadioCtl::take_damaged`]).
//!
//! A reception ends (`Radio::rx_end_seq`) with a frame, a corrupted frame or a collision, which a
//! real receiver sees as a CRC or header error. A frame the link lost was never detected, so it
//! ends none.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::rc::Rc;

use em_radio::timing::{LBT_CAD_SYMBOLS_MIN, lbt_slot_ms, preamble_len_for_sf};
use em_radio::{ModemConfig as AirCfg, time_on_air_ms};
use embermesh::effects::ModemConfig;
use embermesh::radio_ctl::RadioCtl;
use embermesh::tx_guard::TxGate;
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::radio::{Radio, RadioStats, RxMeta, TxOutcome, TxStartError};

use crate::clock::{SimClock, SimRng};

/// Index of a node on the medium.
pub type NodeId = usize;

/// A medium shared by every node and radio of a simulation.
pub type MediumRef = Rc<RefCell<Medium>>;

/// Wake bit: a frame was queued for reception.
pub const WAKE_RX: u8 = 1;
/// Wake bit: a transmission concluded.
pub const WAKE_TX_DONE: u8 = 2;

/// SNR floor per spreading factor 7..=12 (upstream `RadioLibWrapper::packetScore`).
const SNR_THRESHOLD_DB: [f32; 6] = [-7.5, -10.0, -12.5, -15.0, -17.5, -20.0];

/// Received frames a radio keeps before it drops new ones.
const RX_QUEUE_MAX: usize = 32;

/// Bytes in the run a corruption damages.
const CORRUPT_RUN: usize = 5;
/// Fewest and most bits a corruption flips.
const CORRUPT_MIN_BITS: u64 = 4;
const CORRUPT_MAX_BITS: u64 = 8;

/// How a directed link damages frames (see [`Medium::set_corrupt`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Corruption {
    /// Probability in `0.0..=1.0` that a delivered frame is damaged.
    pub prob: f32,
    /// Where the damaged run starts, in bytes from the end of the frame; `None`: anywhere.
    pub from_end: Option<usize>,
    /// Exactly this many bits are flipped; `None`: 4 to 8.
    pub bits: Option<u8>,
}

/// What a directed link does to a frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkParams {
    /// SNR at the receiver in dB.
    pub snr_db: f32,
    /// RSSI at the receiver in dBm (also the strength used for capture).
    pub rssi_dbm: i16,
    /// Probability in `0.0..=1.0` that an otherwise clean frame is lost.
    pub loss: f32,
}

impl Default for LinkParams {
    fn default() -> Self {
        Self {
            snr_db: 8.0,
            rssi_dbm: -80,
            loss: 0.0,
        }
    }
}

/// What happened to a frame at one listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fate {
    /// Handed to the listener's radio.
    Delivered,
    /// The listener was transmitting during the frame.
    HalfDuplex,
    /// Another audible frame overlapped and was not 6 dB weaker.
    Collided,
    /// The link's Bernoulli loss dropped it.
    Lost,
    /// Damaged on the link ([`Medium::set_corrupt`]): a payload CRC error at the listener.
    Damaged,
}

/// One transmission on the medium. The bytes are kept for tests; `Debug` prints the length only.
#[derive(Clone, PartialEq)]
pub struct AirFrame {
    /// The transmitting node.
    pub src: NodeId,
    /// Start, in elapsed simulation milliseconds.
    pub start_ms: u64,
    /// End, in elapsed simulation milliseconds.
    pub end_ms: u64,
    /// The frame.
    pub bytes: Vec<u8>,
    /// Modem parameters it was sent with.
    pub cfg: AirCfg,
    /// Per audible listener, in node order; filled in at the end of the transmission.
    pub heard: Vec<(NodeId, Fate)>,
}

impl fmt::Debug for AirFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AirFrame")
            .field("src", &self.src)
            .field("start_ms", &self.start_ms)
            .field("end_ms", &self.end_ms)
            .field("len", &self.bytes.len())
            .field("heard", &self.heard)
            .finish()
    }
}

fn same_air(a: &AirCfg, b: &AirCfg) -> bool {
    a.freq_hz == b.freq_hz && a.bw_hz == b.bw_hz && a.sf == b.sf && a.cr == b.cr
}

fn to_air(cfg: &ModemConfig, dbm: i8) -> AirCfg {
    AirCfg {
        freq_hz: (f64::from(cfg.freq_mhz) * 1e6).round() as u32,
        bw_hz: (f64::from(cfg.bw_khz) * 1e3).round() as u32,
        sf: cfg.sf,
        cr: cfg.cr,
        tx_power_dbm: dbm,
        sync_word: 0x12,
        preamble_len: preamble_len_for_sf(cfg.sf),
    }
}

/// The modem a node boots with, before its role applies prefs.
pub fn default_modem() -> ModemConfig {
    ModemConfig {
        freq_mhz: 869.618,
        bw_khz: 62.5,
        sf: 8,
        cr: 8,
    }
}

#[derive(Debug)]
struct NodeState {
    present: bool,
    set: ModemConfig,
    dbm: i8,
    air: AirCfg,
    pending: Option<(ModemConfig, i8)>,
    tx: Option<usize>,
    outcome: Option<TxOutcome>,
    rx: VecDeque<(Vec<u8>, RxMeta)>,
    wake: u8,
    stats: RadioStats,
    last_rssi: f32,
    last_snr: f32,
    /// The transmit gate a role published; closed at power-on, like the real radio.
    gate: TxGate,
    /// Frames the closed gate refused.
    blocked: u32,
    /// Damaged-frame capture is on.
    dmg_capture: bool,
    /// The one-frame damaged slot.
    dmg_slot: Option<(Vec<u8>, RxMeta)>,
    /// Damaged frames stored in the slot, and dropped because it was full.
    dmg_captured: u32,
    dmg_dropped: u32,
    /// Receptions ended, and the wrapped clock at the last one (0: none).
    rx_end_seq: u32,
    rx_end_ms: u32,
    rx_start_ms: u32,
    /// The channel check always reads busy ([`Medium::set_cad_jammed`]).
    cad_jammed: bool,
}

impl NodeState {
    fn new() -> Self {
        let set = default_modem();
        Self {
            present: true,
            set,
            dbm: 22,
            air: to_air(&set, 22),
            pending: None,
            tx: None,
            outcome: None,
            rx: VecDeque::new(),
            wake: 0,
            stats: RadioStats::default(),
            last_rssi: 0.0,
            last_snr: 0.0,
            gate: TxGate::Unconfigured,
            blocked: 0,
            dmg_capture: false,
            dmg_slot: None,
            dmg_captured: 0,
            dmg_dropped: 0,
            rx_end_seq: 0,
            rx_end_ms: 0,
            rx_start_ms: 0,
            cad_jammed: false,
        }
    }
}

/// The channel. Create with [`Medium::new_ref`]; nodes attach with [`Medium::add_node`].
#[derive(Debug)]
pub struct Medium {
    clock: SimClock,
    rng: SimRng,
    nodes: Vec<NodeState>,
    links: BTreeMap<(NodeId, NodeId), LinkParams>,
    /// Kept apart from `links`, so existing [`LinkParams`] literals stay valid.
    corrupt: BTreeMap<(NodeId, NodeId), Corruption>,
    log: Vec<AirFrame>,
    active: Vec<usize>,
    max_air_ms: u64,
    /// Strength advantage in dB at which a frame survives an overlap.
    pub capture_db: f32,
    /// Whether overlapping frames interfere (on by default).
    pub collisions: bool,
    /// Whether a frame stays unnoticed by the other radios for its first listen-before-talk slot,
    /// as on air, so that two starts within one slot both read a clear channel and overlap. Off
    /// by default: a frame is noticed at once.
    pub cad_window: bool,
}

impl Medium {
    /// A medium on `clock` whose loss draws come from `seed`.
    pub fn new(clock: SimClock, seed: u64) -> Self {
        Self {
            clock,
            rng: SimRng::new(seed),
            nodes: Vec::new(),
            links: BTreeMap::new(),
            corrupt: BTreeMap::new(),
            log: Vec::new(),
            active: Vec::new(),
            max_air_ms: 0,
            capture_db: 6.0,
            collisions: true,
            cad_window: false,
        }
    }

    /// A shared medium.
    pub fn new_ref(clock: SimClock, seed: u64) -> MediumRef {
        Rc::new(RefCell::new(Self::new(clock, seed)))
    }

    /// Adds a radio and returns its id.
    pub fn add_node(&mut self) -> NodeId {
        self.nodes.push(NodeState::new());
        self.nodes.len() - 1
    }

    /// Detaches a node (power-off): it neither sends nor hears anything again.
    pub fn remove_node(&mut self, id: NodeId) {
        if let Some(n) = self.nodes.get_mut(id) {
            n.present = false;
            n.rx.clear();
            n.dmg_slot = None;
            n.dmg_capture = false;
            n.outcome = None;
            n.wake = 0;
            // A frame it was sending stays on air until its scheduled end.
            n.tx = None;
        }
    }

    /// Resets a node's radio state for a reboot (frames received but not read, an outcome
    /// not collected and a pending modem change are dropped; the modem in force stays until
    /// the role sets it again).
    pub fn reset_radio(&mut self, id: NodeId) {
        if let Some(n) = self.nodes.get_mut(id) {
            n.rx.clear();
            n.dmg_slot = None;
            n.dmg_capture = false;
            n.outcome = None;
            n.pending = None;
            n.wake = 0;
            n.rx_end_seq = 0;
            n.rx_end_ms = 0;
            n.rx_start_ms = 0;
            // The new boot owns a fresh radio. A frame the old boot had on air still finishes
            // for the listeners, but reports no outcome to anybody.
            n.tx = None;
            n.present = true;
            n.set = default_modem();
            n.dbm = 22;
            n.air = to_air(&n.set, n.dbm);
            // A reboot closes the gate until the new boot's role publishes one.
            n.gate = TxGate::Unconfigured;
        }
    }

    /// Makes a node's channel check always read busy (`true`), as next to an interferer that its
    /// receiver cannot decode: every normal send is refused, one without the check goes out.
    pub fn set_cad_jammed(&mut self, id: NodeId, on: bool) {
        if let Some(n) = self.nodes.get_mut(id) {
            n.cad_jammed = on;
        }
    }

    /// Sets (or replaces) the directed link `from -> to`.
    pub fn set_link(&mut self, from: NodeId, to: NodeId, p: LinkParams) {
        self.links.insert((from, to), p);
    }

    /// Makes the directed link `from -> to` damage a delivered frame with probability `prob`:
    /// 4 to 8 distinct bits flipped in a run of 5 bytes placed anywhere in the frame. `prob` 0
    /// removes the corruption.
    pub fn set_corrupt(&mut self, from: NodeId, to: NodeId, prob: f32) {
        self.set_corruption(
            from,
            to,
            Corruption {
                prob,
                from_end: None,
                bits: None,
            },
        );
    }

    /// As [`set_corrupt`](Self::set_corrupt) with the run starting `from_end` bytes before the
    /// end of the frame (where the ciphertext blocks are), so a test knows which block suffers.
    pub fn set_corrupt_tail(&mut self, from: NodeId, to: NodeId, prob: f32, from_end: usize) {
        self.set_corruption(
            from,
            to,
            Corruption {
                prob,
                from_end: Some(from_end),
                bits: None,
            },
        );
    }

    /// As [`set_corrupt_tail`](Self::set_corrupt_tail), flipping exactly `bits` distinct bits
    /// (at most 40) in the run instead of 4 to 8: light damage that a receiver's bit-flip
    /// repair can undo.
    pub fn set_corrupt_bits(
        &mut self,
        from: NodeId,
        to: NodeId,
        prob: f32,
        from_end: usize,
        bits: u8,
    ) {
        self.set_corruption(
            from,
            to,
            Corruption {
                prob,
                from_end: Some(from_end),
                bits: Some(bits),
            },
        );
    }

    fn set_corruption(&mut self, from: NodeId, to: NodeId, c: Corruption) {
        if c.prob > 0.0 {
            self.corrupt.insert((from, to), c);
        } else {
            self.corrupt.remove(&(from, to));
        }
    }

    /// The corruption of the link `from -> to`, if any.
    pub fn corruption(&self, from: NodeId, to: NodeId) -> Option<Corruption> {
        self.corrupt.get(&(from, to)).copied()
    }

    /// `(captured, dropped)` damaged frames of a node's slot.
    pub fn damaged_stats(&self, id: NodeId) -> (u32, u32) {
        self.nodes
            .get(id)
            .map_or((0, 0), |n| (n.dmg_captured, n.dmg_dropped))
    }

    /// Removes the directed link `from -> to`.
    pub fn remove_link(&mut self, from: NodeId, to: NodeId) {
        self.links.remove(&(from, to));
    }

    /// The link `from -> to`, if any.
    pub fn link(&self, from: NodeId, to: NodeId) -> Option<LinkParams> {
        self.links.get(&(from, to)).copied()
    }

    /// Number of attached radios (including removed ones).
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Every transmission so far, in start order.
    pub fn air_log(&self) -> &[AirFrame] {
        &self.log
    }

    /// The modem a node currently runs.
    pub fn modem_of(&self, id: NodeId) -> Option<(ModemConfig, i8)> {
        self.nodes.get(id).map(|n| (n.set, n.dbm))
    }

    fn now(&self) -> u64 {
        self.clock.elapsed_ms()
    }

    /// Whether `dst` can hear a frame sent with `cfg` by `src`.
    fn audible(&self, src: NodeId, dst: NodeId, cfg: &AirCfg) -> bool {
        src != dst
            && self.links.contains_key(&(src, dst))
            && self
                .nodes
                .get(dst)
                .is_some_and(|n| n.present && same_air(&n.air, cfg))
    }

    fn channel_busy(&self, id: NodeId) -> bool {
        let now = self.now();
        let unnoticed = if self.cad_window {
            u64::from(self.slot_ms(id))
        } else {
            0
        };
        self.active.iter().any(|&i| {
            let f = &self.log[i];
            f.start_ms + unnoticed <= now && now < f.end_ms && self.audible(f.src, id, &f.cfg)
        })
    }

    /// Width of a listen-before-talk slot for a node's modem.
    fn slot_ms(&self, id: NodeId) -> u32 {
        self.nodes.get(id).map_or(0, |n| {
            lbt_slot_ms(n.air.sf, n.air.bw_hz, LBT_CAD_SYMBOLS_MIN)
        })
    }

    /// Starts a transmission; `lbt`: with the channel check. A frame being received refuses it
    /// either way.
    fn start_send(&mut self, id: NodeId, frame: &[u8], lbt: bool) -> Result<(), TxStartError> {
        let now = self.now();
        let receiving = self.channel_busy(id);
        let n = &mut self.nodes[id];
        if frame.len() > MAX_TRANS_UNIT {
            return Err(TxStartError::TooLong);
        }
        if !n.gate.is_open() {
            n.blocked += 1;
            return Err(TxStartError::Blocked);
        }
        if n.tx.is_some() {
            return Err(TxStartError::Busy);
        }
        if frame.is_empty() {
            n.outcome = Some(TxOutcome::Failed);
            n.wake |= WAKE_TX_DONE;
            return Ok(());
        }
        if receiving || (lbt && n.cad_jammed) {
            n.outcome = Some(match receiving {
                true => TxOutcome::Gated,
                false => TxOutcome::LbtRefused,
            });
            n.wake |= WAKE_TX_DONE;
            return Ok(());
        }
        let air = n.air;
        let dur = u64::from(time_on_air_ms(&air, frame.len()).max(1));
        self.max_air_ms = self.max_air_ms.max(dur);
        self.log.push(AirFrame {
            src: id,
            start_ms: now,
            end_ms: now + dur,
            bytes: frame.to_vec(),
            cfg: air,
            heard: Vec::new(),
        });
        let idx = self.log.len() - 1;
        self.nodes[id].tx = Some(idx);
        self.active.push(idx);
        Ok(())
    }

    /// The soonest end of a transmission still on air, in elapsed milliseconds.
    pub fn next_tx_end(&self) -> Option<u64> {
        self.active.iter().map(|&i| self.log[i].end_ms).min()
    }

    /// Concludes every transmission that ended at or before now, delivering to listeners.
    pub fn finish_due(&mut self) {
        let now = self.now();
        loop {
            let next = self
                .active
                .iter()
                .copied()
                .filter(|&i| self.log[i].end_ms <= now)
                .min_by_key(|&i| (self.log[i].end_ms, i));
            let Some(idx) = next else { break };
            self.active.retain(|&i| i != idx);
            self.finish(idx);
        }
    }

    fn finish(&mut self, idx: usize) {
        let (src, start, end, cfg) = {
            let f = &self.log[idx];
            (f.src, f.start_ms, f.end_ms, f.cfg)
        };
        let bytes = self.log[idx].bytes.clone();
        let mut heard = Vec::new();
        for dst in 0..self.nodes.len() {
            if !self.audible(src, dst, &cfg) {
                continue;
            }
            let mut fate = self.judge(idx, dst, start, end);
            if fate == Fate::Delivered {
                let link = self.links[&(src, dst)];
                if let Some(bad) = self.damage(src, dst, &bytes) {
                    self.deliver_damaged(dst, bad, link);
                    fate = Fate::Damaged;
                } else {
                    self.deliver(dst, &bytes, link);
                }
            }
            if matches!(fate, Fate::Delivered | Fate::Damaged | Fate::Collided) {
                self.note_rx_end(dst, (fate == Fate::Delivered).then_some(start), end);
            }
            heard.push((dst, fate));
        }
        self.log[idx].heard = heard;
        let n = &mut self.nodes[src];
        if n.tx == Some(idx) {
            n.tx = None;
            n.outcome = Some(TxOutcome::Sent {
                airtime_ms: (end - start) as u32,
            });
            n.wake |= WAKE_TX_DONE;
            if let Some((set, dbm)) = n.pending.take() {
                n.set = set;
                n.dbm = dbm;
                n.air = to_air(&set, dbm);
            }
        }
    }

    /// A reception ended at `end` (elapsed ms), with a frame or an error: a deferred send waits
    /// for it, so the node wakes either way. `start` is known for a decoded frame only.
    fn note_rx_end(&mut self, dst: NodeId, start: Option<u64>, end: u64) {
        let at = self.clock.wrap(end).max(1);
        let from = start.map_or(0, |ms| self.clock.wrap(ms).max(1));
        let n = &mut self.nodes[dst];
        n.rx_end_ms = at;
        n.rx_start_ms = from;
        n.rx_end_seq = n.rx_end_seq.wrapping_add(1);
        n.wake |= WAKE_RX;
    }

    fn judge(&mut self, idx: usize, dst: NodeId, start: u64, end: u64) -> Fate {
        let src = self.log[idx].src;
        let overlaps = |g: &AirFrame| g.start_ms < end && g.end_ms > start;
        // Frames are in start order, so nothing earlier than `start - max_air` overlaps.
        let floor = start.saturating_sub(self.max_air_ms);
        let others = || {
            self.log
                .iter()
                .enumerate()
                .rev()
                .take_while(|(_, g)| g.start_ms >= floor)
                .filter(|(j, g)| *j != idx && overlaps(g))
        };
        if others().any(|(_, g)| g.src == dst) {
            return Fate::HalfDuplex;
        }
        if self.collisions {
            let mine = f32::from(self.links[&(src, dst)].rssi_dbm);
            let beaten = others().any(|(_, g)| {
                self.audible(g.src, dst, &g.cfg)
                    && f32::from(self.links[&(g.src, dst)].rssi_dbm) + self.capture_db > mine
            });
            if beaten {
                return Fate::Collided;
            }
        }
        let loss = self.links[&(src, dst)].loss;
        if loss > 0.0 && self.rng.next_f32() < loss {
            return Fate::Lost;
        }
        Fate::Delivered
    }

    /// A damaged copy of `bytes` if the link `src -> dst` corrupts this frame.
    fn damage(&mut self, src: NodeId, dst: NodeId, bytes: &[u8]) -> Option<Vec<u8>> {
        let c = self.corrupt.get(&(src, dst)).copied()?;
        if bytes.is_empty() || self.rng.next_f32() >= c.prob {
            return None;
        }
        let run = CORRUPT_RUN.min(bytes.len());
        let last = bytes.len() - run;
        let start = match c.from_end {
            Some(t) => bytes.len().saturating_sub(t).min(last),
            None => (self.rng.next_u64() % (last as u64 + 1)) as usize,
        };
        let bits = (run * 8) as u64;
        let want = match c.bits {
            Some(n) => u64::from(n),
            None => {
                CORRUPT_MIN_BITS + self.rng.next_u64() % (CORRUPT_MAX_BITS - CORRUPT_MIN_BITS + 1)
            }
        }
        .clamp(1, bits);
        // Distinct bits, so no flip undoes another and the frame really differs.
        let mut mask = 0u64;
        while u64::from(mask.count_ones()) < want {
            mask |= 1 << (self.rng.next_u64() % bits);
        }
        let mut out = bytes.to_vec();
        for b in 0..bits {
            if mask & (1 << b) != 0 {
                out[start + (b / 8) as usize] ^= 1 << (b % 8);
            }
        }
        Some(out)
    }

    /// A frame whose payload CRC failed: a receive error, kept only in the damaged slot of a
    /// radio that captures (and only while the slot is free).
    fn deliver_damaged(&mut self, dst: NodeId, bytes: Vec<u8>, link: LinkParams) {
        let n = &mut self.nodes[dst];
        n.stats.recv_errors += 1;
        if !n.dmg_capture {
            return;
        }
        if n.dmg_slot.is_some() {
            n.dmg_dropped += 1;
            return;
        }
        let meta = RxMeta {
            len: bytes.len() as u8, // At most MAX_TRANS_UNIT (255).
            snr_q4: (link.snr_db * 4.0).round().clamp(-128.0, 127.0) as i8,
            rssi_dbm: link.rssi_dbm,
        };
        n.dmg_slot = Some((bytes, meta));
        n.dmg_captured += 1;
        n.wake |= WAKE_RX;
    }

    fn deliver(&mut self, dst: NodeId, bytes: &[u8], link: LinkParams) {
        let n = &mut self.nodes[dst];
        if n.rx.len() >= RX_QUEUE_MAX {
            n.stats.recv_errors += 1;
            return;
        }
        let meta = RxMeta {
            len: bytes.len() as u8, // At most MAX_TRANS_UNIT (255).
            snr_q4: (link.snr_db * 4.0).round().clamp(-128.0, 127.0) as i8,
            rssi_dbm: link.rssi_dbm,
        };
        n.rx.push_back((bytes.to_vec(), meta));
        n.wake |= WAKE_RX;
    }

    /// Whether a node has unread wake bits.
    pub fn has_wake(&self, id: NodeId) -> bool {
        self.nodes.get(id).is_some_and(|n| n.wake != 0)
    }

    /// Takes and clears a node's wake bits ([`WAKE_RX`], [`WAKE_TX_DONE`]).
    pub fn take_wake(&mut self, id: NodeId) -> u8 {
        self.nodes
            .get_mut(id)
            .map_or(0, |n| std::mem::take(&mut n.wake))
    }

    /// Whether a node has queued received frames.
    pub fn has_rx(&self, id: NodeId) -> bool {
        self.nodes.get(id).is_some_and(|n| !n.rx.is_empty())
    }
}

/// The [`Radio`] of one node.
#[derive(Debug)]
pub struct SimRadio {
    medium: MediumRef,
    id: NodeId,
}

impl SimRadio {
    /// Attaches a new radio to `medium`.
    pub fn attach(medium: &MediumRef) -> Self {
        let id = medium.borrow_mut().add_node();
        Self {
            medium: Rc::clone(medium),
            id,
        }
    }

    /// A radio for an existing node id (used when a node is rebuilt after a reboot).
    pub fn for_node(medium: &MediumRef, id: NodeId) -> Self {
        Self {
            medium: Rc::clone(medium),
            id,
        }
    }

    /// This radio's node id.
    pub fn id(&self) -> NodeId {
        self.id
    }

    /// The control handle for this radio's modem.
    pub fn ctl(&self) -> SimRadioCtl {
        SimRadioCtl {
            medium: Rc::clone(&self.medium),
            id: self.id,
        }
    }
}

impl Radio for SimRadio {
    fn recv_raw(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        let mut m = self.medium.borrow_mut();
        let n = &mut m.nodes[self.id];
        let (bytes, meta) = n.rx.pop_front()?;
        buf[..bytes.len()].copy_from_slice(&bytes);
        n.last_rssi = f32::from(meta.rssi_dbm);
        n.last_snr = f32::from(meta.snr_q4) / 4.0;
        n.stats.recv += 1;
        Some(meta)
    }

    fn est_airtime_ms(&self, len: usize) -> u32 {
        let m = self.medium.borrow();
        time_on_air_ms(&m.nodes[self.id].air, len)
    }

    fn packet_score(&self, snr: f32, len: usize) -> f32 {
        let m = self.medium.borrow();
        let sf = m.nodes[self.id].air.sf;
        let Some(&threshold) = SNR_THRESHOLD_DB.get(usize::from(sf.wrapping_sub(7))) else {
            return 0.0;
        };
        if snr < threshold {
            return 0.0;
        }
        let success_rate = (snr - threshold) / 10.0;
        let collision_penalty = 1.0 - (len as f32 / 256.0);
        (success_rate * collision_penalty).clamp(0.0, 1.0)
    }

    fn start_send_raw(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        self.medium.borrow_mut().start_send(self.id, frame, true)
    }

    fn start_send_raw_no_lbt(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        self.medium.borrow_mut().start_send(self.id, frame, false)
    }

    fn lbt_slot_ms(&self) -> u32 {
        self.medium.borrow().slot_ms(self.id)
    }

    fn rx_end_seq(&self) -> u32 {
        self.medium.borrow().nodes[self.id].rx_end_seq
    }

    fn last_rx_end_ms(&self) -> u32 {
        self.medium.borrow().nodes[self.id].rx_end_ms
    }

    fn last_rx_start_ms(&self) -> u32 {
        self.medium.borrow().nodes[self.id].rx_start_ms
    }

    fn take_send_outcome(&mut self) -> Option<TxOutcome> {
        let mut m = self.medium.borrow_mut();
        let n = &mut m.nodes[self.id];
        let out = n.outcome.take();
        if matches!(out, Some(TxOutcome::Sent { .. })) {
            n.stats.sent += 1;
        }
        out
    }

    fn is_tx_active(&self) -> bool {
        self.medium.borrow().nodes[self.id].tx.is_some()
    }

    fn on_send_finished(&mut self) {}

    fn is_in_recv_mode(&self) -> bool {
        self.medium.borrow().nodes[self.id].tx.is_none()
    }

    fn is_receiving(&mut self) -> bool {
        let m = self.medium.borrow();
        m.nodes[self.id].tx.is_none() && m.channel_busy(self.id)
    }

    fn noise_floor(&self) -> i16 {
        -120
    }

    fn last_rssi(&self) -> f32 {
        self.medium.borrow().nodes[self.id].last_rssi
    }

    fn last_snr(&self) -> f32 {
        self.medium.borrow().nodes[self.id].last_snr
    }

    fn stats(&self) -> RadioStats {
        self.medium.borrow().nodes[self.id].stats
    }
}

/// Modem control of one node ([`RadioCtl`]). A change made during a transmission applies when
/// it ends.
#[derive(Debug, Clone)]
pub struct SimRadioCtl {
    medium: MediumRef,
    id: NodeId,
}

impl SimRadioCtl {
    fn apply(&self, f: impl FnOnce(&mut ModemConfig, &mut i8)) {
        let mut m = self.medium.borrow_mut();
        let n = &mut m.nodes[self.id];
        let (mut set, mut dbm) = n.pending.unwrap_or((n.set, n.dbm));
        f(&mut set, &mut dbm);
        if n.tx.is_some() {
            n.pending = Some((set, dbm));
        } else {
            n.set = set;
            n.dbm = dbm;
            n.air = to_air(&set, dbm);
        }
    }
}

impl RadioCtl for SimRadioCtl {
    fn set_modem(&mut self, cfg: ModemConfig) {
        self.apply(|s, _| *s = cfg);
    }

    fn set_tx_power(&mut self, dbm: i8) {
        self.apply(|_, d| *d = dbm);
    }

    fn modem(&self) -> Option<(ModemConfig, i8)> {
        self.medium.borrow().modem_of(self.id)
    }

    fn set_tx_gate(&mut self, gate: TxGate) {
        self.medium.borrow_mut().nodes[self.id].gate = gate;
    }

    fn tx_gate(&self) -> TxGate {
        self.medium.borrow().nodes[self.id].gate
    }

    fn tx_blocked(&self) -> u32 {
        self.medium.borrow().nodes[self.id].blocked
    }

    /// Every simulated radio can capture damaged frames.
    fn set_damaged_capture(&mut self, on: bool) -> bool {
        self.medium.borrow_mut().nodes[self.id].dmg_capture = on;
        true
    }

    fn take_damaged(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        let mut m = self.medium.borrow_mut();
        let (bytes, meta) = m.nodes[self.id].dmg_slot.take()?;
        buf[..bytes.len()].copy_from_slice(&bytes);
        Some(meta)
    }
}
