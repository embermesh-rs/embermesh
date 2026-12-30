//! Scenario differential: replays every trace in `vectors/scenario.json` into the Rust
//! `meshcore::mesh::Mesh` and compares its event log and final counters with the C++ oracle's.
//!
//! Replay model: `vectors/README.md`, "Replay model". Per millisecond `t` from `t_start` to `t_end`:
//! set the clock; radio completion check; apply this millisecond's events in file order; one
//! `Mesh::poll`; ZephCore policy only: `Mesh::maintenance` when `ms_until_maintenance == Some(0)`.
//!
//! * `@upstream` cases run with a handler that keeps every `MeshHandler` default except the trace's
//!   policy hooks (`allowPacketForward`, `getExtraAckTransmitCount`, `onPeerPathRecv` result,
//!   `getAirtimeBudgetFactor`, `getDutyCycleWindowMs`). Upstream `recvRaw` is called once per
//!   `loop()`, so the scripted radio hands out at most one frame per poll in this policy.
//! * `@zephcore` cases run with [`Node`] in ZephCore policy: no RX delay, LBT requeue (+ 60 s
//!   starvation), percentage duty cycle with an exemption for the node's own admin packets, computed airtime accounting,
//!   deadline maintenance, an LBT slot draw for every busy retry (`getCADFailRetryDelay`), and
//!   embermesh's `ContentionTracker` behind `on_flood_heard` (`recordDupeIfTracked`),
//!   `on_forward_queued` (`trackRetransmit`), the flood and direct forward delays when
//!   `zc_adaptive_delays` (`computeForwardDelay`), and `ms_until_maintenance`/`on_maintenance`
//!   (`msUntilNextTick`/`tick`).
//!
//! ZephCore's `wake_req` events (the TX-queued callback) describe its event loop and have no Rust
//! counterpart (the Rust mesh returns a `Wake` instead): they are dropped from the expected log.
//! `maintenance` events are compared on their own (`maintenance` field).
//!
//! A mismatch fails unless [`ALLOW`] names it with an accepted reason: the exact events the oracle
//! has more, and the exact counters. An entry that no longer holds fails too. Run:
//! `cargo test -p em-conformance --test p2_scenario -- --nocapture`
//! One scenario with a full event diff: `SCENARIO=scenario/25-tx-timeout@upstream cargo test
//! -p em-conformance --test p2_scenario one_scenario -- --nocapture`.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;

use embermesh::ext::MAINTENANCE_IDLE;
use embermesh::ext::contention::{ContentionTracker, packet_hash32};
use embermesh::policy::{ZcConfigSource, ZcPolicy, ZcPolicyConfig};
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::dispatcher::{
    AdminExempt, AirtimeAccounting, DutyCycle, Env, ForwardLimits, LbtRefusal, LbtStats,
};
use meshcore::envelope::Envelope;
use meshcore::identity::{GroupChannel, Identity, LocalIdentity};
use meshcore::mesh::{
    EnvelopePeer, MAX_HASH_MATCHES, MAX_SEARCH_RESULTS, Mesh, MeshCtx, MeshHandler,
};
use meshcore::packet::Packet;
use meshcore::radio::{Radio, RxMeta, TxOutcome, TxStartError};
use meshcore::rng::Rng;
use meshcore::time::{ClockError, MillisClock, RtcClock, TimeSource};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------------------------
// Allow-list
// ---------------------------------------------------------------------------------------------

/// An event of the oracle's log that EmberMesh does not have.
enum Extra {
    /// A repeated packet: its `tx` at `t` and its `log_tx` at `done`.
    Relay {
        t: u32,
        bytes: &'static str,
        done: u32,
        len: u32,
    },
    /// An ACK reported to the app.
    Ack { t: u32, crc: u32 },
}

impl Extra {
    fn events(&self) -> Vec<Value> {
        match *self {
            Self::Relay {
                t,
                bytes,
                done,
                len,
            } => vec![
                json!({"t": t, "ev": "tx", "bytes": bytes}),
                json!({"t": done, "ev": "log_tx", "len": len}),
            ],
            Self::Ack { t, crc } => vec![json!({"t": t, "ev": "ack", "crc": crc})],
        }
    }
}

/// One case with a deliberate divergence. The rest of its log and counters must agree.
struct Allow {
    id: &'static str,
    reason: &'static str,
    /// Taken out of the oracle's log before the comparison; each must be there.
    extra: &'static [Extra],
    /// `(counter, oracle's value, ours)`, both exact.
    finals: &'static [(&'static str, u32, u32)],
}

const MULTIPART_ACK: &str = "a multipart ACK and the plain ACK with the same checksum are one \
                             packet, as in ZephCore 1.19.2: the second is a duplicate. MeshCore \
                             forwards and reports both. docs/differences.md, Taken from ZephCore \
                             1.19.2";
const FLOOD_63_HOPS: &str = "a flood that took 63 hops is not relayed, as in ZephCore 1.19.2: \
                             MeshCore appends its hash and the 6-bit hop count wraps to 0. \
                             docs/differences.md, Taken from ZephCore 1.19.2";

/// The deliberate divergences (accepted differences only).
const ALLOW: &[Allow] = &[
    Allow {
        id: "scenario/41-multipart-ack-then-ack@upstream",
        reason: MULTIPART_ACK,
        extra: &[Extra::Relay {
            t: 1400,
            bytes: "0e012e04030201",
            done: 1427,
            len: 7,
        }],
        finals: &[
            ("direct_dups", 0, 1),
            ("sent_direct", 2, 1),
            ("total_air_ms", 54, 27),
        ],
    },
    Allow {
        id: "scenario/42-ack-then-multipart-ack@upstream",
        reason: MULTIPART_ACK,
        extra: &[Extra::Relay {
            t: 2000,
            bytes: "0e012e04030201",
            done: 2027,
            len: 7,
        }],
        finals: &[
            ("direct_dups", 0, 1),
            ("sent_direct", 2, 1),
            ("total_air_ms", 54, 27),
        ],
    },
    Allow {
        id: "scenario/43-multipart-ack-then-ack-extra@upstream",
        reason: MULTIPART_ACK,
        extra: &[
            Extra::Relay {
                t: 1400,
                bytes: "2a012e1304030201",
                done: 1428,
                len: 8,
            },
            Extra::Relay {
                t: 1729,
                bytes: "0e012e04030201",
                done: 1756,
                len: 7,
            },
        ],
        finals: &[
            ("direct_dups", 0, 1),
            ("sent_direct", 4, 2),
            ("total_air_ms", 110, 55),
        ],
    },
    Allow {
        id: "scenario/44-multipart-ack-to-dut@upstream",
        reason: MULTIPART_ACK,
        extra: &[Extra::Ack {
            t: 1400,
            crc: 0x0102_0304,
        }],
        finals: &[("direct_dups", 0, 1)],
    },
    Allow {
        id: "scenario/47-flood-63-hops@upstream",
        reason: FLOOD_63_HOPS,
        extra: &[Extra::Relay {
            t: 1468,
            bytes: "11400e510b74c645553835be463aadaffbeb851de34e535248368e28e170eda8966905f15365\
                 1b3f53b6c8ee289aab18c8968738cd8093228aee51155c69d7e6577f9202c06ac430043e08d5\
                 0fabd335fb54e569e385748a6b4a8ae8ec811cf94b5ab0cef003815065657241",
            done: 1596,
            len: 108,
        }],
        finals: &[
            ("rng_consumed", 4, 0),
            ("sent_flood", 1, 0),
            ("total_air_ms", 128, 0),
            ("tx_budget_ms", 1799872, 1800000),
        ],
    },
];

// ---------------------------------------------------------------------------------------------
// Shared scripted environment
// ---------------------------------------------------------------------------------------------

type Log = Rc<RefCell<Vec<Value>>>;

#[derive(Clone)]
struct Now(Rc<Cell<u32>>);

impl MillisClock for Now {
    fn millis(&self) -> u32 {
        self.0.get()
    }
}

struct Rtc {
    base: u32,
    now: Now,
}

impl RtcClock for Rtc {
    fn now(&self) -> u32 {
        self.base + self.now.0.get() / 1000
    }
    fn set(&mut self, _t: u32, _src: TimeSource) -> Result<(), ClockError> {
        Ok(())
    }
}

/// Replays the trace's `rng` bytes; zeros (and `exhausted`) past the end.
struct ScriptRng {
    bytes: Vec<u8>,
    pos: usize,
    exhausted: bool,
}

impl Rng for ScriptRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for b in dest {
            if let Some(&v) = self.bytes.get(self.pos) {
                *b = v;
                self.pos += 1;
            } else {
                self.exhausted = true;
                *b = 0;
            }
        }
    }
}

fn emit(log: &Log, now: &Now, ev: &str, fields: Value) {
    let mut o = json!({"t": now.0.get(), "ev": ev});
    if let (Value::Object(m), Value::Object(f)) = (&mut o, fields) {
        m.extend(f);
    }
    log.borrow_mut().push(o);
}

struct RxFrame {
    bytes: Vec<u8>,
    snr: f32,
    rssi: f32,
    score: f32,
}

/// The README radio model (`oracle/src/script_radio.hpp`) behind the Rust `Radio` trait.
///
/// A `refuse_tx` refusal (C++ `startSendRaw` returning false) is expressed as follows: `start_send_raw` succeeds and the outcome is `TxOutcome::LbtRefused`. A `fail_tx`
/// transmit ends without a completion latch, so no outcome is ever reported (as in C++).
///
/// With `refusal_delay` 0, which every vector uses, the refusal is collected in the poll that
/// started the send, as in C++. The firmware's radio task reports it in a later poll: a longer
/// delay does the same, with the radio reading as transmitting until then.
struct ScriptRadio {
    now: Now,
    log: Log,
    zc: bool,
    air_base: u32,
    air_per_byte: u32,
    rxq: VecDeque<RxFrame>,
    last_score: f32,
    last_snr: f32,
    last_rssi: f32,
    busy: bool,
    refuse: u32,
    fail_next: u32,
    tx_active: bool,
    tx_latched: bool,
    tx_failing: bool,
    tx_end: u32,
    tx_len: usize,
    /// A refusal, and when it can be collected.
    refused_pending: Option<(TxOutcome, u32)>,
    /// Polls (one per ms) between a start and its refusal.
    refusal_delay: u32,
    /// `gate_tx`: this many starts are refused by the radio's own receive gate.
    gate: u32,
    /// Upstream: one `recvRaw` per `loop()`.
    one_frame_per_poll: bool,
    popped_this_poll: bool,
    /// `radio.lbt_slot_ms` (0 = unknown).
    lbt_slot: u32,
    /// Moved by the `rx_end` events only.
    rx_end_seq: u32,
    rx_end_at: u32,
    /// 0 when the event has no `start`.
    rx_start_at: u32,
}

impl ScriptRadio {
    fn airtime(&self, len: usize) -> u32 {
        self.air_base + self.air_per_byte * len as u32
    }

    fn isr(&mut self) {
        let now = self.now.0.get();
        if self.tx_active && (now.wrapping_sub(self.tx_end) as i32) >= 0 {
            self.tx_active = false;
            if !self.tx_failing {
                self.tx_latched = true;
            }
        }
    }
}

impl ScriptRadio {
    /// Refuses a transmit with `outcome`, logged as `ev`.
    fn refuse(&mut self, ev: &str, outcome: TxOutcome, frame: &[u8]) {
        emit(&self.log, &self.now, ev, json!({"bytes": hex(frame)}));
        self.refused_pending = Some((outcome, self.now.0.get() + self.refusal_delay));
    }

    /// Starts a transmit, logged as `ev`.
    fn start(&mut self, ev: &str, frame: &[u8]) {
        emit(&self.log, &self.now, ev, json!({"bytes": hex(frame)}));
        self.tx_active = true;
        self.tx_latched = false;
        self.tx_failing = self.fail_next > 0;
        self.fail_next = self.fail_next.saturating_sub(1);
        self.tx_len = frame.len();
        self.tx_end = self.now.0.get().wrapping_add(self.airtime(frame.len()));
    }
}

impl Radio for ScriptRadio {
    fn recv_raw(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        if self.one_frame_per_poll && self.popped_this_poll {
            return None;
        }
        let f = self.rxq.pop_front()?;
        self.popped_this_poll = true;
        let n = f.bytes.len().min(MAX_TRANS_UNIT);
        buf[..n].copy_from_slice(&f.bytes[..n]);
        self.last_snr = f.snr;
        self.last_rssi = f.rssi;
        self.last_score = f.score;
        Some(RxMeta {
            len: n as u8,
            // C++: `pkt->_snr = getLastSNR() * 4.0f` into an int8_t (truncation).
            snr_q4: (f.snr * 4.0) as i8,
            rssi_dbm: f.rssi as i16,
        })
    }
    fn est_airtime_ms(&self, len: usize) -> u32 {
        self.airtime(len)
    }
    fn packet_score(&self, _snr: f32, _len: usize) -> f32 {
        self.last_score
    }
    fn start_send_raw(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        if self.gate > 0 {
            self.gate -= 1;
            self.refuse("tx_gated", TxOutcome::Gated, frame);
            return Ok(());
        }
        if self.refuse > 0 {
            self.refuse -= 1;
            self.refuse("tx_refused", TxOutcome::LbtRefused, frame);
            return Ok(());
        }
        self.start("tx", frame);
        Ok(())
    }
    fn start_send_raw_no_lbt(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        // Never refused, and `refuse_tx` keeps its count.
        self.start("tx_nolbt", frame);
        Ok(())
    }
    fn lbt_slot_ms(&self) -> u32 {
        self.lbt_slot
    }
    fn rx_end_seq(&self) -> u32 {
        self.rx_end_seq
    }
    fn last_rx_end_ms(&self) -> u32 {
        self.rx_end_at
    }
    fn last_rx_start_ms(&self) -> u32 {
        self.rx_start_at
    }
    fn take_send_outcome(&mut self) -> Option<TxOutcome> {
        if let Some((outcome, at)) = self.refused_pending
            && self.now.0.get() >= at
        {
            self.refused_pending = None;
            return Some(outcome);
        }
        if self.tx_latched {
            self.tx_latched = false;
            return Some(TxOutcome::Sent {
                airtime_ms: self.airtime(self.tx_len),
            });
        }
        None
    }
    fn is_tx_active(&self) -> bool {
        self.tx_active || self.refused_pending.is_some()
    }
    fn on_send_finished(&mut self) {
        self.tx_active = false;
        self.tx_latched = false;
    }
    fn is_in_recv_mode(&self) -> bool {
        !self.tx_active
    }
    fn is_receiving(&mut self) -> bool {
        self.busy
    }
    fn recover_rx_state(&mut self) {
        // Only ZephCore has `recoverRxState`; the Rust dispatcher calls it under Requeue only.
        emit(&self.log, &self.now, "recover_rx", json!({}));
        if !self.zc {
            emit(
                &self.log,
                &self.now,
                "harness_error",
                json!({"what": "recover_rx_state called in upstream policy"}),
            );
        }
        self.busy = false;
    }
    fn last_rssi(&self) -> f32 {
        self.last_rssi
    }
    fn last_snr(&self) -> f32 {
        self.last_snr
    }
}

// ---------------------------------------------------------------------------------------------
// Handler: upstream policy (defaults) or ZephCore policy
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Policy {
    forward: bool,
    extra_acks: u8,
    path_accept: bool,
    zc_adaptive_delays: bool,
    zc_duty_pct: u8,
    up_airtime_budget_factor: f32,
    duty_window_ms: u32,
    zc_lbt_ceiling_ms: u32,
}

impl Policy {
    /// The ceiling in the whole seconds `cad.ceiling` has.
    fn ceiling_s(&self) -> u8 {
        let ms = self.zc_lbt_ceiling_ms;
        assert!(ms.is_multiple_of(1000), "ceiling {ms} ms");
        u8::try_from(ms / 1000).expect("ceiling in seconds")
    }
}

struct Node {
    zc: bool,
    pol: Policy,
    self_id: LocalIdentity,
    peers: Vec<[u8; 32]>,
    chans: Vec<GroupChannel>,
    log: Log,
    now: Now,
    contention: ContentionTracker,
}

impl Node {
    fn ev(&self, ev: &str, fields: Value) {
        emit(&self.log, &self.now, ev, fields);
    }

    /// `Mesh::getLbtWindowMs`, written out here rather than taken from `embermesh`, as the draw is.
    fn window_ms(&self, lbt_slot_ms: u32) -> u32 {
        let slot = if lbt_slot_ms == 0 { 10 } else { lbt_slot_ms };
        let slots = if self.contention.is_warmed_up() {
            ((2.0 * self.contention.contention_estimate()) as u32 + 2).clamp(16, 64)
        } else {
            16
        };
        slot * slots
    }

    /// `Mesh::getCADFailRetryDelay`.
    fn slot_draw(&self, rng: &mut dyn Rng, lbt_slot_ms: u32) -> u32 {
        let slot = if lbt_slot_ms == 0 { 10 } else { lbt_slot_ms };
        slot * (1 + rng.next_int(0, u32::MAX) % (self.window_ms(slot) / slot))
    }

    /// `Mesh::computeForwardDelay`.
    fn forward_delay(&self, ctx: &mut MeshCtx<'_>) -> u32 {
        let slot = ctx.lbt_slot_ms();
        let d = self.slot_draw(ctx.rng(), slot);
        d.saturating_sub(ctx.ms_since_rx_end()).max(1)
    }
}

impl MeshHandler for Node {
    // ---- dispatcher policy ----
    fn rx_delay_ms(&self, score: f32, airtime_ms: u32) -> u32 {
        if self.zc {
            0
        } else {
            meshcore::dispatcher::upstream_rx_delay_ms(score, airtime_ms)
        }
    }
    fn cad_fail_retry_delay_ms(&self, rng: &mut dyn Rng, lbt_slot_ms: u32) -> u32 {
        if self.zc {
            self.slot_draw(rng, lbt_slot_ms)
        } else {
            // The `MeshHandler` default (upstream `Mesh::getCADFailRetryDelay`).
            rng.next_int(1, 4) * 120
        }
    }
    fn lbt_window_ms(&self, lbt_slot_ms: u32) -> u32 {
        if self.zc {
            self.window_ms(lbt_slot_ms)
        } else {
            0
        }
    }
    fn rx_stuck_duration_ms(&self, mtu_airtime_ms: u32) -> Option<u32> {
        // Dispatcher::getRxStuckDuration
        self.zc.then(|| (3 * mtu_airtime_ms).max(10_000))
    }
    fn lbt_ceiling_ms(&self) -> u32 {
        self.pol.zc_lbt_ceiling_ms
    }
    fn duty_cycle(&self) -> DutyCycle {
        if self.zc {
            DutyCycle::Percent {
                pct: self.pol.zc_duty_pct,
                admin_exempt: AdminExempt::Local,
            }
        } else {
            DutyCycle::AirtimeBudgetFactor(self.pol.up_airtime_budget_factor)
        }
    }
    fn duty_cycle_window_ms(&self) -> u32 {
        self.pol.duty_window_ms
    }
    fn lbt_refusal(&self) -> LbtRefusal {
        if self.zc {
            LbtRefusal::Requeue
        } else {
            LbtRefusal::Drop
        }
    }
    fn tx_starvation_ms(&self) -> Option<u32> {
        self.zc.then_some(60_000)
    }
    fn airtime_accounting(&self) -> AirtimeAccounting {
        if self.zc {
            AirtimeAccounting::Reported
        } else {
            AirtimeAccounting::WallClock
        }
    }
    fn deadline_maintenance(&self) -> bool {
        self.zc
    }

    // ---- mesh policy ----
    fn allow_packet_forward(&mut self, _ctx: &mut MeshCtx<'_>, _p: &Packet) -> bool {
        self.pol.forward
    }
    fn retransmit_delay_ms(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> u32 {
        if self.zc && self.pol.zc_adaptive_delays {
            self.forward_delay(ctx)
        } else {
            base_retransmit_delay_ms(ctx, p)
        }
    }
    fn direct_retransmit_delay_ms(&mut self, ctx: &mut MeshCtx<'_>, _p: &Packet) -> u32 {
        if self.zc && self.pol.zc_adaptive_delays {
            self.forward_delay(ctx)
        } else {
            0
        }
    }
    fn extra_ack_transmit_count(&self) -> u8 {
        self.pol.extra_acks
    }
    fn on_flood_heard(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        if !self.zc {
            return;
        }
        let h = packet_hash32(p);
        self.contention.record_dupe_if_tracked(h, ctx.millis());
        // passivelyTrackFloods() is false in the oracle's Node (Mesh default).
    }
    fn on_forward_queued(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        if self.zc {
            self.contention
                .track_retransmit(packet_hash32(p), ctx.millis());
        }
    }
    fn ms_until_maintenance(&self, now: u32) -> Option<u32> {
        if !self.zc {
            return None;
        }
        let t = self.contention.ms_until_next_tick(now);
        (t != MAINTENANCE_IDLE).then_some(t)
    }
    fn on_maintenance(&mut self, ctx: &mut MeshCtx<'_>) {
        if self.zc {
            self.contention.tick(ctx.millis());
        }
    }

    // ---- lookups ----
    fn search_peers_by_hash(
        &mut self,
        _self_id: &meshcore::identity::LocalIdentity,
        hash: u8,
        out: &mut heapless::Vec<u16, MAX_SEARCH_RESULTS>,
    ) {
        for (i, p) in self.peers.iter().enumerate() {
            if p[0] == hash && out.push(i as u16).is_err() {
                break;
            }
        }
    }
    fn peer_shared_secret(
        &mut self,
        _self_id: &meshcore::identity::LocalIdentity,
        idx: u16,
        out: &mut [u8; 32],
    ) {
        if let Some(s) = self.self_id.shared_secret(&self.peers[usize::from(idx)]) {
            out.copy_from_slice(s.as_bytes());
        }
    }
    fn search_channels_by_hash(
        &mut self,
        hash: u8,
        out: &mut heapless::Vec<GroupChannel, MAX_HASH_MATCHES>,
    ) {
        for c in &self.chans {
            if c.hash[0] == hash && out.push(c.clone()).is_err() {
                break;
            }
        }
    }

    // ---- events ----
    fn on_peer_data_recv(
        &mut self,
        _ctx: &mut MeshCtx<'_>,
        _p: &Packet,
        ty: u8,
        sender: u16,
        _secret: &[u8; 32],
        data: &[u8],
    ) {
        self.ev(
            "peer_data",
            json!({"type": ty, "peer": sender, "data": hex(data)}),
        );
    }
    fn on_peer_path_recv(
        &mut self,
        _ctx: &mut MeshCtx<'_>,
        _p: &Packet,
        sender: u16,
        _secret: &[u8; 32],
        path: &[u8],
        path_len: u8,
        extra_type: u8,
        extra: &[u8],
    ) -> bool {
        self.ev(
            "peer_path",
            json!({"peer": sender, "path_len": path_len, "path": hex(path),
                   "extra_type": extra_type, "extra": hex(extra)}),
        );
        self.pol.path_accept
    }
    fn on_advert_recv(
        &mut self,
        _ctx: &mut MeshCtx<'_>,
        _p: &Packet,
        id: &Identity,
        ts: u32,
        app_data: &[u8],
    ) {
        self.ev(
            "advert",
            json!({"pub": hex(&id.pub_key), "ts": ts, "app_data": hex(app_data)}),
        );
    }
    fn on_anon_data_recv(
        &mut self,
        _ctx: &mut MeshCtx<'_>,
        _p: &Packet,
        _secret: &[u8; 32],
        sender: &Identity,
        data: &[u8],
    ) {
        self.ev(
            "anon_data",
            json!({"sender": hex(&sender.pub_key), "data": hex(data)}),
        );
    }
    fn on_group_data_recv(
        &mut self,
        _ctx: &mut MeshCtx<'_>,
        _p: &Packet,
        ty: u8,
        ch: &GroupChannel,
        data: &[u8],
    ) {
        let idx = self
            .chans
            .iter()
            .position(|c| c.secret == ch.secret && c.hash == ch.hash)
            .map_or(-1, |i| i as i64);
        self.ev(
            "group_data",
            json!({"type": ty, "channel": idx, "data": hex(data)}),
        );
    }
    fn on_ack_recv(&mut self, _ctx: &mut MeshCtx<'_>, _p: &Packet, ack: u32) -> bool {
        self.ev("ack", json!({"crc": ack}));
        false
    }
    fn on_trace_recv(
        &mut self,
        _ctx: &mut MeshCtx<'_>,
        _p: &Packet,
        tag: u32,
        auth: u32,
        flags: u8,
        snrs: &[u8],
        hashes: &[u8],
    ) {
        self.ev(
            "trace",
            json!({"tag": tag, "auth": auth, "flags": flags, "snrs": hex(snrs),
                   "hashes": hex(hashes)}),
        );
    }
    fn on_control_data_recv(&mut self, _ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.ev(
            "control",
            json!({"payload": hex(&p.payload[..usize::from(p.payload_len)])}),
        );
    }
    fn on_raw_data_recv(&mut self, _ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.ev(
            "raw",
            json!({"payload": hex(&p.payload[..usize::from(p.payload_len)])}),
        );
    }

    // ---- logging ----
    fn log_rx(&mut self, _p: &Packet, len: usize, _score: f32) {
        self.ev("log_rx", json!({"len": len}));
    }
    fn log_tx(&mut self, _p: &Packet, len: usize) {
        self.ev("log_tx", json!({"len": len}));
    }
    fn log_tx_fail(&mut self, _p: &Packet, len: usize) {
        self.ev("log_tx_fail", json!({"len": len}));
    }
}

// ---------------------------------------------------------------------------------------------
// Replay
// ---------------------------------------------------------------------------------------------

struct Outcome {
    out: Vec<Value>,
    maintenance: Vec<Value>,
    finals: BTreeMap<String, Value>,
    /// The refusal streak at the end of the trace.
    lbt: LbtStats,
    /// The production policy asked for a CAD relief.
    relaxed: bool,
}

/// `Mesh::getRetransmitDelay`, which a trace without `zc_adaptive_delays` keeps.
fn base_retransmit_delay_ms(ctx: &mut MeshCtx<'_>, p: &Packet) -> u32 {
    let t = ctx.airtime_ms(p.raw_len()) * 52 / 50 / 2;
    ctx.rng().next_int(0, 5) * t
}

/// The production [`ZcPolicy`] under a trace's policy. Every production role draws its forward
/// delays (`computeForwardDelay`) and keeps the one-hour duty window; a trace may ask for
/// MeshCore's own delays (`zc_adaptive_delays` false) or another window, and only those two are
/// answered here. The rest goes to `ZcPolicy`; the lint keeps a new `MeshHandler` hook from being
/// answered by the trait's default instead.
struct TracePolicy(ZcPolicy<Node>);

impl TracePolicy {
    fn pol(&self) -> Policy {
        self.0.inner().pol
    }
}

#[deny(clippy::missing_trait_methods)]
impl MeshHandler for TracePolicy {
    fn rx_delay_ms(&self, score: f32, airtime_ms: u32) -> u32 {
        self.0.rx_delay_ms(score, airtime_ms)
    }
    fn cad_fail_retry_delay_ms(&self, rng: &mut dyn Rng, lbt_slot_ms: u32) -> u32 {
        self.0.cad_fail_retry_delay_ms(rng, lbt_slot_ms)
    }
    fn lbt_window_ms(&self, lbt_slot_ms: u32) -> u32 {
        self.0.lbt_window_ms(lbt_slot_ms)
    }
    fn cad_fail_max_duration_ms(&self) -> u32 {
        self.0.cad_fail_max_duration_ms()
    }
    fn rx_stuck_duration_ms(&self, mtu_airtime_ms: u32) -> Option<u32> {
        self.0.rx_stuck_duration_ms(mtu_airtime_ms)
    }
    fn lbt_ceiling_ms(&self) -> u32 {
        self.0.lbt_ceiling_ms()
    }
    fn interference_threshold(&self) -> i16 {
        self.0.interference_threshold()
    }
    fn duty_cycle(&self) -> DutyCycle {
        self.0.duty_cycle()
    }
    fn duty_cycle_window_ms(&self) -> u32 {
        match self.pol().duty_window_ms {
            // The one-hour traces check the production value.
            3_600_000 => self.0.duty_cycle_window_ms(),
            other => other,
        }
    }
    fn lbt_refusal(&self) -> LbtRefusal {
        self.0.lbt_refusal()
    }
    fn tx_starvation_ms(&self) -> Option<u32> {
        self.0.tx_starvation_ms()
    }
    fn on_tx_starvation(&mut self, streak_ms: u32) {
        self.0.on_tx_starvation(streak_ms);
    }
    fn airtime_accounting(&self) -> AirtimeAccounting {
        self.0.airtime_accounting()
    }
    fn deadline_maintenance(&self) -> bool {
        self.0.deadline_maintenance()
    }
    fn forward_limits(&self, pool: usize) -> ForwardLimits {
        self.0.forward_limits(pool)
    }
    fn retransmit_delay_ms(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> u32 {
        if self.pol().zc_adaptive_delays {
            self.0.retransmit_delay_ms(ctx, p)
        } else {
            base_retransmit_delay_ms(ctx, p)
        }
    }
    fn direct_retransmit_delay_ms(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> u32 {
        if self.pol().zc_adaptive_delays {
            self.0.direct_retransmit_delay_ms(ctx, p)
        } else {
            0
        }
    }
    fn initial_flood_jitter_ms(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> u32 {
        self.0.initial_flood_jitter_ms(ctx, p)
    }
    fn filter_recv_flood(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> bool {
        self.0.filter_recv_flood(ctx, p)
    }
    fn allow_packet_forward(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> bool {
        self.0.allow_packet_forward(ctx, p)
    }
    fn extra_ack_transmit_count(&self) -> u8 {
        self.0.extra_ack_transmit_count()
    }
    fn mac_fail_throttle(&self) -> bool {
        self.0.mac_fail_throttle()
    }
    fn on_flood_heard(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.0.on_flood_heard(ctx, p);
    }
    fn on_duplicate_heard(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.0.on_duplicate_heard(ctx, p);
    }
    fn on_forward_queued(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.0.on_forward_queued(ctx, p);
    }
    fn ms_until_maintenance(&self, now: u32) -> Option<u32> {
        self.0.ms_until_maintenance(now)
    }
    fn on_maintenance(&mut self, ctx: &mut MeshCtx<'_>) {
        self.0.on_maintenance(ctx);
    }
    fn search_peers_by_hash(
        &mut self,
        self_id: &LocalIdentity,
        hash: u8,
        out: &mut heapless::Vec<u16, MAX_SEARCH_RESULTS>,
    ) {
        self.0.search_peers_by_hash(self_id, hash, out);
    }
    fn peer_shared_secret(&mut self, self_id: &LocalIdentity, idx: u16, out: &mut [u8; 32]) {
        self.0.peer_shared_secret(self_id, idx, out);
    }
    fn search_channels_by_hash(
        &mut self,
        hash: u8,
        out: &mut heapless::Vec<GroupChannel, MAX_HASH_MATCHES>,
    ) {
        self.0.search_channels_by_hash(hash, out);
    }
    fn accept_envelope(&mut self, from: EnvelopePeer<'_>, env: Envelope) -> bool {
        self.0.accept_envelope(from, env)
    }
    fn on_peer_data_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        ty: u8,
        sender: u16,
        secret: &[u8; 32],
        data: &[u8],
    ) {
        self.0.on_peer_data_recv(ctx, p, ty, sender, secret, data);
    }
    fn on_peer_path_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        sender: u16,
        secret: &[u8; 32],
        path: &[u8],
        path_len: u8,
        extra_type: u8,
        extra: &[u8],
    ) -> bool {
        self.0
            .on_peer_path_recv(ctx, p, sender, secret, path, path_len, extra_type, extra)
    }
    fn on_advert_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        id: &Identity,
        ts: u32,
        app_data: &[u8],
    ) {
        self.0.on_advert_recv(ctx, p, id, ts, app_data);
    }
    fn on_anon_data_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        secret: &[u8; 32],
        sender: &Identity,
        data: &[u8],
    ) {
        self.0.on_anon_data_recv(ctx, p, secret, sender, data);
    }
    fn on_group_data_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        ty: u8,
        ch: &GroupChannel,
        data: &[u8],
    ) {
        self.0.on_group_data_recv(ctx, p, ty, ch, data);
    }
    fn on_ack_recv(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet, ack: u32) -> bool {
        self.0.on_ack_recv(ctx, p, ack)
    }
    fn on_trace_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        tag: u32,
        auth: u32,
        flags: u8,
        snrs: &[u8],
        hashes: &[u8],
    ) {
        self.0.on_trace_recv(ctx, p, tag, auth, flags, snrs, hashes);
    }
    fn on_control_data_recv(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.0.on_control_data_recv(ctx, p);
    }
    fn on_raw_data_recv(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.0.on_raw_data_recv(ctx, p);
    }
    fn log_rx_raw(&mut self, snr: f32, rssi: f32, raw: &[u8]) {
        self.0.log_rx_raw(snr, rssi, raw);
    }
    fn log_rx(&mut self, p: &Packet, len: usize, score: f32) {
        self.0.log_rx(p, len, score);
    }
    fn log_tx(&mut self, p: &Packet, len: usize) {
        self.0.log_tx(p, len);
    }
    fn log_tx_fail(&mut self, p: &Packet, len: usize) {
        self.0.log_tx_fail(p, len);
    }
    fn log_tx_requeued(&mut self, p: &Packet, len: usize) {
        self.0.log_tx_requeued(p, len);
    }
}

/// A scenario handler that exposes the harness [`Node`] (lookups, event log).
trait Driven: MeshHandler {
    fn node(&mut self) -> &mut Node;
}

impl Driven for Node {
    fn node(&mut self) -> &mut Node {
        self
    }
}

impl Driven for TracePolicy {
    fn node(&mut self) -> &mut Node {
        self.0.inner_mut()
    }
}

/// The trace's ZephCore policy values, as the production policy reads them.
impl ZcConfigSource for Node {
    fn zc_config(&self) -> ZcPolicyConfig {
        ZcPolicyConfig {
            duty_pct: self.pol.zc_duty_pct,
            interference_threshold: 0,
            initial_flood_jitter: None,
            // The oracle has no flood resend.
            flood_retry: 0,
            flood_retry_wait_ms: 0,
            lbt_ceiling_s: self.pol.ceiling_s(),
        }
    }
}

/// Which handler runs a case.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// `@upstream`: `Node` with MeshHandler defaults.
    Upstream,
    /// `@zephcore` through the production `embermesh::policy::ZcPolicy<Node>` in [`TracePolicy`] (inner `Node` in
    /// upstream mode supplies only lookups, `allow_packet_forward`, `extra_ack_transmit_count`
    /// and the event log).
    ZcProduction,
    /// `@zephcore` through the harness's own reference `Node` (the scenario handler), for comparison.
    ZcReference,
}

fn send<H: Driven>(
    mesh: &mut Mesh<ScriptRadio>,
    handler: &mut H,
    env: &mut Env<'_>,
    e: &Value,
) -> bool {
    let node = handler.node();
    let kind = e["kind"].as_u64().unwrap();
    let route = e["route"].as_u64().unwrap();
    let a0 = e["a0"].as_u64().unwrap();
    let a1 = e["a1"].as_u64().unwrap();
    let a2 = e["a2"].as_u64().unwrap();
    let data = hx(&e["data"]);
    let path = hx(&e["path"]);
    let path_len = e["path_len"].as_u64().unwrap() as u8;
    let rpath = hx(&e["rpath"]);
    let rpath_len = e["rpath_len"].as_u64().unwrap() as u8;
    let hs = e["path_hash_size"].as_u64().unwrap() as u8;
    let delay = e["delay_ms"].as_u64().unwrap() as u32;
    let codes = [
        e["codes"][0].as_u64().unwrap() as u16,
        e["codes"][1].as_u64().unwrap() as u16,
    ];
    let peers = node.peers.clone();
    let chans = node.chans.clone();
    let secret: [u8; 32] = if matches!(kind, 1 | 2 | 6) {
        *node
            .self_id
            .shared_secret(&peers[a1 as usize])
            .expect("honest peer")
            .as_bytes()
    } else {
        [0; 32]
    };
    let secret_for = |_: u64| secret;
    mesh.with_ctx(handler, env, |handler, ctx| {
        let h = match kind {
            0 => ctx.create_advert(&data),
            1 => ctx.create_datagram(
                a0 as u8,
                &Identity::new(peers[a1 as usize]),
                &secret_for(a1),
                &data,
                Envelope::V1,
            ),
            2 => ctx.create_anon_datagram(
                a0 as u8,
                &Identity::new(peers[a1 as usize]),
                &secret_for(a1),
                &data,
                Envelope::V1,
            ),
            3 => ctx.create_group_datagram(a0 as u8, &chans[a1 as usize], &data, Envelope::V1),
            4 => ctx.create_ack(a0 as u32),
            5 => ctx.create_multi_ack(a0 as u32, a1 as u8),
            6 => ctx.create_path_return(
                &peers[a1 as usize][..1],
                &secret_for(a1),
                &rpath,
                rpath_len,
                a0 as u8,
                &data,
                Envelope::V1,
            ),
            7 => ctx.create_raw_data(&data),
            8 => ctx.create_trace(a0 as u32, a1 as u32, a2 as u8),
            9 => ctx.create_control_data(&data),
            _ => None,
        };
        handler
            .node()
            .ev("send", json!({"kind": kind, "created": h.is_some()}));
        let Some(h) = h else {
            return false;
        };
        match route {
            0 => ctx.send_flood(h, None, delay, hs),
            1 => ctx.send_direct(h, &path, path_len, delay),
            2 => ctx.send_zero_hop(h, None, delay),
            3 => ctx.send_flood(h, Some(codes), delay, hs),
            4 => ctx.send_zero_hop(h, Some(codes), delay),
            _ => ctx.release(h),
        }
        true
    })
}

fn default_mode(case: &Value) -> Mode {
    if case["oracle"] == "zephcore" {
        Mode::ZcProduction
    } else {
        Mode::Upstream
    }
}

fn replay(case: &Value) -> Outcome {
    replay_with(case, None, default_mode(case))
}

/// `drain_all`: override the upstream one-frame-per-poll radio (None = README model).
fn replay_with(case: &Value, drain_all: Option<bool>, mode: Mode) -> Outcome {
    let i = &case["input"];
    let zc = case["oracle"] == "zephcore";
    let p = &i["policy"];
    let pol = Policy {
        forward: p["forward"].as_bool().unwrap(),
        extra_acks: p["extra_acks"].as_u64().unwrap() as u8,
        path_accept: p["path_accept"].as_bool().unwrap(),
        zc_adaptive_delays: p["zc_adaptive_delays"].as_bool().unwrap(),
        zc_duty_pct: p["zc_duty_pct"].as_u64().unwrap() as u8,
        up_airtime_budget_factor: p["up_airtime_budget_factor"].as_f64().unwrap() as f32,
        duty_window_ms: p["duty_window_ms"].as_u64().unwrap() as u32,
        zc_lbt_ceiling_ms: p["zc_lbt_ceiling_ms"].as_u64().unwrap_or(0) as u32,
    };
    let t_start = i["t_start"].as_u64().unwrap() as u32;
    let now = Now(Rc::new(Cell::new(t_start)));
    let log: Log = Rc::new(RefCell::new(Vec::new()));

    let mut blob = hx(&i["node"]["prv"]);
    blob.extend(hx(&i["node"]["pub"]));
    let self_id = LocalIdentity::import(&blob).expect("node identity");
    let self_id2 = LocalIdentity::import(&blob).expect("node identity");

    let radio = ScriptRadio {
        now: now.clone(),
        log: log.clone(),
        zc,
        air_base: i["radio"]["airtime_base_ms"].as_u64().unwrap() as u32,
        air_per_byte: i["radio"]["airtime_per_byte_ms"].as_u64().unwrap() as u32,
        rxq: VecDeque::new(),
        last_score: 0.0,
        last_snr: 0.0,
        last_rssi: 0.0,
        busy: false,
        refuse: 0,
        fail_next: 0,
        tx_active: false,
        tx_latched: false,
        tx_failing: false,
        tx_end: 0,
        tx_len: 0,
        refused_pending: None,
        refusal_delay: i["radio"]["refusal_delay_ms"].as_u64().unwrap_or(0) as u32,
        gate: 0,
        one_frame_per_poll: !drain_all.unwrap_or(zc),
        popped_this_poll: false,
        lbt_slot: i["radio"]["lbt_slot_ms"].as_u64().unwrap_or(0) as u32,
        rx_end_seq: 0,
        rx_end_at: 0,
        rx_start_at: 0,
    };
    let mut node = Node {
        // In production mode the policy is ZcPolicy's; the inner Node keeps upstream hooks.
        zc: mode == Mode::ZcReference,
        pol,
        self_id: self_id2,
        peers: i["peers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| hx(v).try_into().unwrap())
            .collect(),
        chans: i["channels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| GroupChannel {
                hash: [c["hash"].as_u64().unwrap() as u8],
                secret: hx(&c["secret"]).try_into().unwrap(),
            })
            .collect(),
        log: log.clone(),
        now: now.clone(),
        contention: ContentionTracker::new(),
    };
    let rtc = Rtc {
        base: i["rtc_base"].as_u64().unwrap() as u32,
        now: now.clone(),
    };
    let rng = ScriptRng {
        bytes: hx(&i["rng"]),
        pos: 0,
        exhausted: false,
    };
    let mut mesh: Mesh<ScriptRadio> = Mesh::new(radio, self_id, t_start);
    let mut rng = rng;
    let mut rtc = rtc;
    let mut relaxed = false;
    let (maintenance, rng) = match mode {
        Mode::ZcProduction => {
            let mut h = TracePolicy(ZcPolicy::new(node));
            let r = drive(&mut mesh, &mut h, i, zc, &now, &mut rtc, &mut rng);
            relaxed = h.0.take_cad_relax();
            r
        }
        _ => drive(&mut mesh, &mut node, i, zc, &now, &mut rtc, &mut rng),
    };
    let lbt = mesh.lbt_stats(now.0.get());
    finish_outcome(&mut mesh, rng, &log, maintenance, lbt, relaxed)
}

fn drive<'r, H: Driven>(
    mesh: &mut Mesh<ScriptRadio>,
    node: &mut H,
    i: &Value,
    zc: bool,
    now: &Now,
    rtc: &mut Rtc,
    rng: &'r mut ScriptRng,
) -> (Vec<Value>, &'r mut ScriptRng) {
    let t_start = i["t_start"].as_u64().unwrap() as u32;
    let t_end = i["t_end"].as_u64().unwrap() as u32;
    let events = i["events"].as_array().unwrap();
    let mut ei = 0;
    let mut maintenance = Vec::new();

    for t in t_start..=t_end {
        now.0.set(t);
        mesh.radio().isr();
        while ei < events.len() && events[ei]["t"].as_u64().unwrap() as u32 == t {
            let e = &events[ei];
            ei += 1;
            match e["ev"].as_str().unwrap() {
                "rx" => mesh.radio().rxq.push_back(RxFrame {
                    bytes: hx(&e["frame"]),
                    snr: e["snr"].as_f64().unwrap() as f32,
                    rssi: e["rssi"].as_f64().unwrap() as f32,
                    score: e["score"].as_f64().unwrap() as f32,
                }),
                "busy" => mesh.radio().busy = e["on"].as_bool().unwrap(),
                "gate_tx" => mesh.radio().gate = e["count"].as_u64().unwrap() as u32,
                "refuse_tx" => mesh.radio().refuse = e["count"].as_u64().unwrap() as u32,
                "rx_end" => {
                    let r = mesh.radio();
                    r.rx_end_seq = r.rx_end_seq.wrapping_add(1);
                    r.rx_end_at = e["at"].as_u64().unwrap() as u32;
                    r.rx_start_at = e["start"].as_u64().unwrap_or(0) as u32;
                }
                "fail_tx" => mesh.radio().fail_next = e["count"].as_u64().unwrap() as u32,
                "send" => {
                    let mut env = Env {
                        ms: now,
                        rtc: &mut *rtc,
                        rng: &mut *rng,
                    };
                    send(mesh, node, &mut env, e);
                }
                other => panic!("unknown event {other}"),
            }
        }
        mesh.radio().popped_this_poll = false;
        let mut env = Env {
            ms: now,
            rtc: &mut *rtc,
            rng: &mut *rng,
        };
        mesh.poll(node, &mut env);
        if zc && mesh.ms_until_maintenance(node, t) == Some(0) {
            maintenance.push(json!({"t": t, "ev": "maintenance"}));
            mesh.maintenance(node, &mut env);
        }
    }
    assert_eq!(ei, events.len(), "events past t_end");
    (maintenance, rng)
}

fn finish_outcome(
    mesh: &mut Mesh<ScriptRadio>,
    rng: &mut ScriptRng,
    log: &Log,
    maintenance: Vec<Value>,
    lbt: LbtStats,
    relaxed: bool,
) -> Outcome {
    let st = mesh.stats();
    let pool = mesh.dispatcher().pool();
    let mut finals = BTreeMap::new();
    for (k, v) in [
        ("sent_flood", json!(st.sent_flood)),
        ("sent_direct", json!(st.sent_direct)),
        ("recv_flood", json!(st.recv_flood)),
        ("recv_direct", json!(st.recv_direct)),
        ("total_air_ms", json!(st.total_air_ms)),
        ("rx_air_ms", json!(st.rx_air_ms)),
        ("tx_budget_ms", json!(st.tx_budget_ms)),
        ("err_flags", json!(st.err_flags)),
        ("free_packets", json!(pool.free_count())),
        ("queued_outbound", json!(pool.outbound_total())),
        ("rng_consumed", json!(rng.pos)),
        ("rng_exhausted", json!(rng.exhausted)),
        ("flood_dups", json!(mesh.tables().num_flood_dups())),
        ("direct_dups", json!(mesh.tables().num_direct_dups())),
        ("rx_pending", json!(mesh.radio().rxq.len())),
    ] {
        finals.insert(k.to_string(), v);
    }
    let out = log.borrow().clone();
    Outcome {
        out,
        maintenance,
        finals,
        lbt,
        relaxed,
    }
}

// ---------------------------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------------------------

fn load(name: &str) -> Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../ember-meshcore/vectors")
        .join(name);
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hx(v: &Value) -> Vec<u8> {
    let s = v.as_str().unwrap_or_else(|| panic!("not hex: {v}"));
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn short(v: &Value) -> String {
    let s = v.to_string();
    if s.len() > 300 {
        format!("{}...", &s[..300])
    } else {
        s
    }
}

/// First difference between two event lists, with a little context.
fn diff_events(exp: &[Value], act: &[Value]) -> Option<String> {
    let n = exp.len().max(act.len());
    for k in 0..n {
        if exp.get(k) != act.get(k) {
            let lo = k.saturating_sub(2);
            let mut s = format!(
                "first difference at event #{k} (expected {} events, got {})\n",
                exp.len(),
                act.len()
            );
            for j in lo..(k + 3).min(n) {
                s += &format!(
                    "      [{j}] expected {}\n      [{j}] actual   {}\n",
                    exp.get(j).map_or("-".into(), short),
                    act.get(j).map_or("-".into(), short)
                );
            }
            return Some(s);
        }
    }
    None
}

struct CaseResult {
    id: String,
    /// `(field, detail)` mismatches not allow-listed.
    fails: Vec<(String, String)>,
    /// Its divergence is the one in the allow-list.
    allowed: bool,
}

fn check_case(case: &Value) -> CaseResult {
    check_case_mode(case, default_mode(case))
}

fn check_case_mode(case: &Value, mode: Mode) -> CaseResult {
    let id = case["id"].as_str().unwrap().to_string();
    let got = replay_with(case, None, mode);
    let exp_all = case["expect"]["out"].as_array().unwrap();
    let mut exp_out: Vec<Value> = exp_all
        .iter()
        .filter(|e| e["ev"] != "wake_req" && e["ev"] != "maintenance")
        .cloned()
        .collect();
    let exp_maint: Vec<Value> = exp_all
        .iter()
        .filter(|e| e["ev"] == "maintenance")
        .cloned()
        .collect();
    let allow = ALLOW.iter().find(|a| a.id == id);
    let mut r = CaseResult {
        id,
        fails: vec![],
        allowed: allow.is_some(),
    };
    let mut note = |field: &str, detail: String| r.fails.push((field.to_string(), detail));
    for e in allow.iter().flat_map(|a| a.extra).flat_map(Extra::events) {
        match exp_out.iter().position(|x| *x == e) {
            Some(at) => drop(exp_out.remove(at)),
            None => note("out", format!("not in the oracle's log: {e}")),
        }
    }
    if let Some(d) = diff_events(&exp_out, &got.out) {
        note("out", d);
    }
    if let Some(d) = diff_events(&exp_maint, &got.maintenance) {
        note("maintenance", d);
    }
    let ef = case["expect"]["final"].as_object().unwrap();
    for (k, v) in ef {
        let a = got.finals.get(k).cloned().unwrap_or(Value::Null);
        let pinned = allow.and_then(|x| x.finals.iter().find(|f| f.0 == k));
        let (oracle, ours) = match pinned {
            Some(&(_, oracle, ours)) => (json!(oracle), json!(ours)),
            None => (v.clone(), v.clone()),
        };
        if (v, &a) != (&oracle, &ours) {
            note(
                &format!("final.{k}"),
                format!("expected {ours} (oracle {oracle}), actual {a} (oracle {v})"),
            );
        }
    }
    r
}

fn run_all() -> Vec<CaseResult> {
    let doc = load("scenario.json");
    doc["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(check_case)
        .collect()
}

#[test]
fn scenario_differential() {
    let res = run_all();
    let mut table = String::new();
    let mut n_fail = 0;
    for r in &res {
        let status = if !r.fails.is_empty() {
            n_fail += 1;
            "FAIL"
        } else if r.allowed {
            "allow-listed"
        } else {
            "pass"
        };
        let fields: Vec<&str> = r.fails.iter().map(|(f, _)| f.as_str()).collect();
        table += &format!("  {:<45} {:<12} {}\n", r.id, status, fields.join(","));
    }
    println!("== scenario: {} cases, {n_fail} FAILED\n{table}", res.len());
    for a in ALLOW {
        println!("   allow [{}]: {}", a.id, a.reason);
    }
    for r in &res {
        for (f, d) in &r.fails {
            println!("FAIL {} [{f}]\n    {d}", r.id);
        }
    }
    assert_eq!(n_fail, 0, "{n_fail} scenario cases diverge");
}

/// Replays one scenario (env `SCENARIO=<id>`) and prints both logs in full.
#[test]
fn one_scenario() {
    let Ok(want) = std::env::var("SCENARIO") else {
        return;
    };
    let doc = load("scenario.json");
    let case = doc["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == want.as_str())
        .unwrap_or_else(|| panic!("no case {want}"));
    let got = replay(case);
    println!("-- expected (wake_req dropped)");
    for e in case["expect"]["out"].as_array().unwrap() {
        if e["ev"] != "wake_req" {
            println!("  {}", short(e));
        }
    }
    println!("-- actual");
    for e in &got.out {
        println!("  {}", short(e));
    }
    println!("-- final expected {}", case["expect"]["final"]);
    println!(
        "-- final actual   {}",
        serde_json::to_string(&got.finals).unwrap()
    );
}

/// Every allow-listed case and counter exists: the differential itself pins their values.
#[test]
fn allow_list_has_no_stale_entries() {
    let doc = load("scenario.json");
    for a in ALLOW {
        let mut cases = doc["cases"].as_array().unwrap().iter();
        let case = cases.find(|c| c["id"] == a.id);
        let finals = &case.unwrap_or_else(|| panic!("no case {}", a.id))["expect"]["final"];
        for (k, oracle, ours) in a.finals {
            assert!(!finals[k].is_null(), "{} {k}", a.id);
            assert_ne!(oracle, ours, "{} {k}", a.id);
        }
    }
}

/// Informational (never fails): which upstream-policy scenarios change if the radio hands the
/// Rust dispatcher every queued frame per poll, as real radios do (the Rust
/// drains the whole RX ring per poll; upstream reads one frame per `loop()`).
#[test]
fn upstream_drain_all_effect() {
    let doc = load("scenario.json");
    for c in doc["cases"].as_array().unwrap() {
        if c["oracle"] != "upstream" {
            continue;
        }
        let a = replay_with(c, Some(false), Mode::Upstream);
        let b = replay_with(c, Some(true), Mode::Upstream);
        if a.out != b.out || a.finals != b.finals {
            println!(
                "drain-all changes {}: {}",
                c["id"],
                diff_events(&a.out, &b.out).unwrap_or_else(|| "final counters only".into())
            );
        }
    }
}

/// The reference ZephCore handler (`Node` in ZephCore mode) on every `@zephcore` trace. It
/// separates a divergence in the production `ZcPolicy` from one in meshcore itself.
#[test]
fn zephcore_reference_handler() {
    let doc = load("scenario.json");
    let mut fails = vec![];
    for c in doc["cases"].as_array().unwrap() {
        if c["oracle"] != "zephcore" {
            continue;
        }
        let r = check_case_mode(c, Mode::ZcReference);
        for (f, d) in r.fails {
            fails.push(format!("FAIL {} [{f}] (reference handler)\n    {d}", r.id));
        }
    }
    for f in &fails {
        println!("{f}");
    }
    assert!(
        fails.is_empty(),
        "{} reference-handler divergences",
        fails.len()
    );
}

// ---------------------------------------------------------------------------------------------
// Refusals reported in a later poll
// ---------------------------------------------------------------------------------------------

/// Runs the production policy for `t_end` ms from 1000 over `events`, with each refusal reported
/// `delay` polls after its start. The LBT slot is 20 ms and the RNG gives zeros, so every retry
/// draw is one slot. This has no oracle: C++ reports a refusal at once.
fn late(delay: u32, t_end: u32, events: Value) -> Outcome {
    late_with(delay, t_end, "", events)
}

/// As [`late`], with the RNG bytes `rng`.
fn late_with(delay: u32, t_end: u32, rng: &str, events: Value) -> Outcome {
    let doc = load("scenario.json");
    let mut case = doc["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["oracle"] == "zephcore")
        .expect("a ZephCore case")
        .clone();
    let i = &mut case["input"];
    i["t_start"] = json!(1000);
    i["t_end"] = json!(t_end);
    i["rng"] = json!(rng);
    i["events"] = events;
    i["policy"]["zc_duty_pct"] = json!(100);
    i["policy"]["duty_window_ms"] = json!(3_600_000);
    i["policy"]["zc_lbt_ceiling_ms"] = json!(0);
    i["radio"]["lbt_slot_ms"] = json!(20);
    i["radio"]["refusal_delay_ms"] = json!(delay);
    replay(&case)
}

/// Queues a zero-hop raw packet with payload `data`.
fn raw(t: u32, data: &str) -> Value {
    json!({"t": t, "ev": "send", "kind": 7, "route": 2, "a0": 0, "a1": 0, "a2": 0, "data": data,
           "path": "", "path_len": 0, "rpath": "", "rpath_len": 0, "path_hash_size": 1,
           "delay_ms": 0, "codes": [0, 0]})
}

/// `(time, event, last payload byte)` of every transmit start, refused or not.
fn starts(o: &Outcome) -> Vec<(u64, &str, &str)> {
    o.out
        .iter()
        .filter(|e| e["ev"].as_str().unwrap().starts_with("tx"))
        .map(|e| {
            let b = e["bytes"].as_str().unwrap();
            (
                e["t"].as_u64().unwrap(),
                e["ev"].as_str().unwrap(),
                &b[b.len() - 2..],
            )
        })
        .collect()
}

/// A second packet queued while the refusal is outstanding does not overtake the refused one, and
/// without a reception the hold runs one draw from when the refusal is known.
#[test]
fn a_late_refusal_keeps_its_place_and_holds_from_its_report() {
    for (kind, ev) in [("refuse_tx", "tx_refused"), ("gate_tx", "tx_gated")] {
        for delay in [0, 1, 5] {
            let o = late(
                delay,
                1500,
                json!([{"t": 1000, "ev": kind, "count": 1}, raw(1000, "aa"), raw(1001, "bb")]),
            );
            let s = starts(&o);
            assert_eq!(s.len(), 3, "{kind} {delay}: {s:?}");
            assert_eq!(s[0], (1000, ev, "aa"), "{kind} {delay}");
            let again = u64::from(1000 + delay + 20);
            assert_eq!(s[1], (again, "tx", "aa"), "{kind} {delay}");
            assert_eq!((s[2].1, s[2].2), ("tx", "bb"), "{kind} {delay}");
            assert_eq!(o.finals["free_packets"], 32);
        }
    }
}

/// A reception that ends between the start and the late refusal is not missed: the retry counts
/// from its end, at the same time as if the refusal had been immediate.
#[test]
fn a_reception_that_ends_before_a_late_refusal_sets_the_retry() {
    for (kind, ev) in [("refuse_tx", "tx_refused"), ("gate_tx", "tx_gated")] {
        for delay in [0, 1, 5, 12] {
            let o = late(
                delay,
                1500,
                json!([
                    {"t": 1000, "ev": kind, "count": 1},
                    raw(1000, "aa"),
                    raw(1002, "bb"),
                    {"t": 1003, "ev": "rx_end", "at": 1003},
                ]),
            );
            let s = starts(&o);
            assert_eq!(
                s[..2],
                [(1000, ev, "aa"), (1023, "tx", "aa")],
                "{kind} {delay}"
            );
            assert_eq!((s[2].1, s[2].2), ("tx", "bb"), "{kind} {delay}");
        }
    }
}

/// The same with a reception whose start is known: the retry takes what was left of the backoff,
/// one slot here, not a fresh draw, which would be 8 slots with these RNG bytes.
#[test]
fn a_late_refusal_resumes_the_backoff_the_reception_stopped() {
    for (kind, ev) in [("refuse_tx", "tx_refused"), ("gate_tx", "tx_gated")] {
        for delay in [0, 1, 5, 12] {
            let o = late_with(
                delay,
                1500,
                &"07000000".repeat(8),
                json!([
                    {"t": 1000, "ev": "rx_end", "at": 1000, "start": 900},
                    {"t": 1010, "ev": kind, "count": 1},
                    raw(1010, "aa"),
                    {"t": 1013, "ev": "rx_end", "at": 1013, "start": 1001},
                ]),
            );
            assert_eq!(
                starts(&o),
                [(1010, ev, "aa"), (1033, "tx", "aa")],
                "{kind} {delay}"
            );
        }
    }
}

/// Late busy verdicts build one streak, which asks for a CAD relief after 60 s and ends with a
/// clear send. Late receive-gate refusals over the same time do neither.
#[test]
fn late_busy_verdicts_feed_the_streak_and_gate_refusals_do_not() {
    for delay in [0, 5] {
        let run = |kind: &str, count: u32, t_end| {
            late(
                delay,
                t_end,
                json!([{"t": 1000, "ev": kind, "count": count}, raw(1000, "aa"), raw(1001, "bb")]),
            )
        };
        let o = run("refuse_tx", 1_000_000, 60_000);
        assert!(!o.relaxed, "{delay}: not before 60 s");
        assert_eq!(o.lbt.streak_ms, 60_000 - 1000 - delay);
        assert_eq!(o.lbt.refusals, 255);
        assert!(run("refuse_tx", 1_000_000, 62_000).relaxed, "{delay}");

        let o = run("refuse_tx", 3, 2_000);
        assert_eq!((o.lbt.streak_ms, o.lbt.refusals), (0, 0), "{delay}");
        // First refusal to the clear start: three holds, and two more reports.
        assert_eq!(o.lbt.max_ms, 3 * 20 + 2 * delay, "{delay}");

        let o = run("gate_tx", 1_000_000, 62_000);
        assert!(!o.relaxed, "{delay}");
        assert_eq!(
            (o.lbt.streak_ms, o.lbt.max_ms, o.lbt.refusals),
            (0, 0, 0),
            "{delay}"
        );
        // Queued, or in flight when the trace ends.
        assert_eq!(o.finals["free_packets"], 30, "both packets are kept");
    }
}
