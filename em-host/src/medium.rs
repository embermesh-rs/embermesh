//! The shared radio channel: directed links, airtime, half-duplex, collisions and loss.
//!
//! Everything is deterministic: node and link iteration is ordered, and the only randomness is
//! the seeded [`SimRng`] used for Bernoulli loss.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::rc::Rc;

use em_radio::timing::preamble_len_for_sf;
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
    log: Vec<AirFrame>,
    active: Vec<usize>,
    max_air_ms: u64,
    /// Strength advantage in dB at which a frame survives an overlap.
    pub capture_db: f32,
    /// Whether overlapping frames interfere (on by default).
    pub collisions: bool,
}

impl Medium {
    /// A medium on `clock` whose loss draws come from `seed`.
    pub fn new(clock: SimClock, seed: u64) -> Self {
        Self {
            clock,
            rng: SimRng::new(seed),
            nodes: Vec::new(),
            links: BTreeMap::new(),
            log: Vec::new(),
            active: Vec::new(),
            max_air_ms: 0,
            capture_db: 6.0,
            collisions: true,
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
            n.outcome = None;
            n.pending = None;
            n.wake = 0;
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

    /// Sets (or replaces) the directed link `from -> to`.
    pub fn set_link(&mut self, from: NodeId, to: NodeId, p: LinkParams) {
        self.links.insert((from, to), p);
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
        self.active.iter().any(|&i| {
            let f = &self.log[i];
            f.start_ms <= now && now < f.end_ms && self.audible(f.src, id, &f.cfg)
        })
    }

    fn start_send(&mut self, id: NodeId, frame: &[u8]) -> Result<(), TxStartError> {
        let now = self.now();
        let busy = self.channel_busy(id);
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
        if busy {
            n.outcome = Some(TxOutcome::LbtRefused);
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
            let fate = self.judge(idx, dst, start, end);
            if fate == Fate::Delivered {
                let link = self.links[&(src, dst)];
                self.deliver(dst, &bytes, link);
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
        self.medium.borrow_mut().start_send(self.id, frame)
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
}
