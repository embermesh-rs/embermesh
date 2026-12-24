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
//!   starvation), percentage duty cycle with admin exemption, computed airtime accounting,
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
//! A mismatch fails unless `(case id, field)` is in [`ALLOW`] with an accepted reason;
//! stale entries fail too. Run:
//! `cargo test -p em-conformance --test p2_scenario -- --nocapture`
//! One scenario with a full event diff: `SCENARIO=scenario/25-tx-timeout@upstream cargo test
//! -p em-conformance --test p2_scenario one_scenario -- --nocapture`.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet, VecDeque};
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

struct Allow {
    name: &'static str,
    reason: &'static str,
    /// `(case id, field)`; field is `out`, `maintenance` or `final.<key>`.
    entries: &'static [(&'static str, &'static str)],
}

/// The traces in which ZephCore's admin exemption lets other packets out on a spent duty budget.
/// Production exempts only the node's own admin packet (`AdminExempt::Local`), so these run with
/// ZephCore's rule. `the_production_admin_exemption_sends_only_the_admin_packet` runs the same trace
/// with the production rule. Every other trace runs with the production rule.
const ADMIN_GATE_TRACES: &[&str] = &["scenario/21-duty-cycle-admin@zephcore"];

/// Named, deliberate divergences (accepted differences only).
const ALLOW: &[Allow] = &[];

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
    /// Run the production policy with ZephCore's admin exemption ([`ADMIN_GATE_TRACES`]).
    zc_admin_gate: bool,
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

    /// `Mesh::getCADFailRetryDelay`, written out here rather than taken from `embermesh`.
    fn slot_draw(&self, rng: &mut dyn Rng, lbt_slot_ms: u32) -> u32 {
        let slot = if lbt_slot_ms == 0 { 10 } else { lbt_slot_ms };
        let win = if self.contention.is_warmed_up() {
            ((2.0 * self.contention.contention_estimate()) as u32 + 2).clamp(10, 64)
        } else {
            10
        };
        slot * (1 + rng.next_int(0, u32::MAX) % win)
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
                admin_exempt: AdminExempt::AnyDue,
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
        match self.0.duty_cycle() {
            DutyCycle::Percent { pct, .. } if self.pol().zc_admin_gate => DutyCycle::Percent {
                pct,
                admin_exempt: AdminExempt::AnyDue,
            },
            production => production,
        }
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

fn replay_with(case: &Value, drain_all: Option<bool>, mode: Mode) -> Outcome {
    let id = case["id"].as_str().unwrap();
    replay_gate(case, drain_all, mode, ADMIN_GATE_TRACES.contains(&id))
}

/// `drain_all`: override the upstream one-frame-per-poll radio (None = README model).
/// `admin_gate`: ZephCore's admin exemption in place of the production one.
fn replay_gate(case: &Value, drain_all: Option<bool>, mode: Mode, admin_gate: bool) -> Outcome {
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
        zc_admin_gate: admin_gate,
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

fn allowed(id: &str, field: &str) -> Option<&'static str> {
    ALLOW.iter().find_map(|a| {
        a.entries
            .iter()
            .any(|(i, f)| *i == id && *f == field)
            .then_some(a.name)
    })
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
    /// `(field, allow name)` mismatches covered by the allow-list.
    allowed: Vec<(String, &'static str)>,
}

fn check_case(case: &Value) -> CaseResult {
    check_case_mode(case, default_mode(case))
}

fn check_case_mode(case: &Value, mode: Mode) -> CaseResult {
    let id = case["id"].as_str().unwrap().to_string();
    let got = replay_with(case, None, mode);
    let exp_all = case["expect"]["out"].as_array().unwrap();
    let exp_out: Vec<Value> = exp_all
        .iter()
        .filter(|e| e["ev"] != "wake_req" && e["ev"] != "maintenance")
        .cloned()
        .collect();
    let exp_maint: Vec<Value> = exp_all
        .iter()
        .filter(|e| e["ev"] == "maintenance")
        .cloned()
        .collect();
    let mut r = CaseResult {
        id: id.clone(),
        fails: vec![],
        allowed: vec![],
    };
    let mut note = |field: &str, detail: String| match allowed(&id, field) {
        Some(a) => r.allowed.push((field.to_string(), a)),
        None => r.fails.push((field.to_string(), detail)),
    };
    if let Some(d) = diff_events(&exp_out, &got.out) {
        note("out", d);
    }
    if let Some(d) = diff_events(&exp_maint, &got.maintenance) {
        note("maintenance", d);
    }
    let ef = case["expect"]["final"].as_object().unwrap();
    for (k, v) in ef {
        let a = got.finals.get(k).cloned().unwrap_or(Value::Null);
        if &a != v {
            note(&format!("final.{k}"), format!("expected {v}, actual {a}"));
        }
    }
    r
}

static HITS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

fn run_all() -> Vec<CaseResult> {
    let doc = load("scenario.json");
    let res: Vec<CaseResult> = doc["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(check_case)
        .collect();
    let mut hits = HITS.lock().unwrap();
    for r in &res {
        for (f, _) in &r.allowed {
            hits.push((r.id.clone(), f.clone()));
        }
    }
    res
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
        } else if !r.allowed.is_empty() {
            "allow-listed"
        } else {
            "pass"
        };
        let fields: Vec<&str> = r.fails.iter().map(|(f, _)| f.as_str()).collect();
        let allow: Vec<String> = r.allowed.iter().map(|(f, a)| format!("{f}:{a}")).collect();
        table += &format!(
            "  {:<45} {:<12} {} {}\n",
            r.id,
            status,
            fields.join(","),
            allow.join(",")
        );
    }
    println!("== scenario: {} cases, {n_fail} FAILED\n{table}", res.len());
    for a in ALLOW {
        println!("   allow [{}]: {}", a.name, a.reason);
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

#[test]
fn allow_list_has_no_stale_entries() {
    let _ = run_all();
    let hits: HashSet<(String, String)> = HITS.lock().unwrap().iter().cloned().collect();
    let mut stale = vec![];
    for a in ALLOW {
        for (id, f) in a.entries {
            if !hits.contains(&(id.to_string(), f.to_string())) {
                stale.push(format!("[{}] {id} {f}", a.name));
            }
        }
    }
    assert!(stale.is_empty(), "stale entries:\n{}", stale.join("\n"));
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

/// The trace that needs ZephCore's admin exemption, with the production one. The budget is spent
/// on raw packets and more of them wait when the node's own REQ is queued at 2500 ms. ZephCore then
/// sends every raw packet and the REQ last; production sends the REQ at once and nothing else
/// before the budget is back.
#[test]
fn the_production_admin_exemption_sends_only_the_admin_packet() {
    let doc = load("scenario.json");
    let [id] = ADMIN_GATE_TRACES else {
        panic!("one trace expected");
    };
    let case = doc["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == *id)
        .expect("the trace");
    // `(time, is the REQ)` of every transmission from the REQ on.
    let sent = |admin_gate: bool| -> Vec<(u64, bool)> {
        replay_gate(case, None, Mode::ZcProduction, admin_gate)
            .out
            .iter()
            .filter(|e| e["ev"] == "tx" && e["t"].as_u64().unwrap() >= 2500)
            .map(|e| {
                let header = &e["bytes"].as_str().unwrap()[..2];
                (e["t"].as_u64().unwrap(), header == "01")
            })
            .collect()
    };
    let zephcore = sent(true);
    assert_eq!(zephcore[0], (2500, false));
    assert_eq!(zephcore.iter().position(|s| s.1), Some(10));

    let production = sent(false);
    assert_eq!(production[0], (2500, true));
    assert_eq!(production.iter().filter(|s| s.1).count(), 1);
    // The raw packets wait for budget: each takes 154 ms of airtime at 10 %. ZephCore sends
    // them back to back.
    assert!(production.len() > 2, "the others follow");
    for w in production[1..].windows(2) {
        assert!(w[1].0 - w[0].0 >= 1500, "{production:?}");
    }
    assert!(zephcore[1].0 - zephcore[0].0 < 200);
}

// ---------------------------------------------------------------------------------------------
// Refusals reported in a later poll
// ---------------------------------------------------------------------------------------------

/// Runs the production policy for `t_end` ms from 1000 over `events`, with each refusal reported
/// `delay` polls after its start. The LBT slot is 20 ms and the RNG gives zeros, so every retry
/// draw is one slot. This has no oracle: C++ reports a refusal at once.
fn late(delay: u32, t_end: u32, events: Value) -> Outcome {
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
    i["rng"] = json!("");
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
