//! ZephCore's dispatcher and mesh policy as a wrapper around a role's own handler.
//! The production version of the conformance scenario's `Node`.
//!
//! [`ZcPolicy`] owns the dispatcher policy and the listen-before-talk slot draws,
//! composes the contention hooks
//! with the inner handler, and forwards the rest.

use heapless::Vec;
use meshcore::chat::{ChatHandler, ChatMesh};
use meshcore::dispatcher::{AdminExempt, AirtimeAccounting, DutyCycle, ForwardLimits, LbtRefusal};
use meshcore::identity::{GroupChannel, Identity, LocalIdentity};
use meshcore::mesh::{MAX_HASH_MATCHES, MAX_SEARCH_RESULTS, MeshCtx, MeshHandler};
use meshcore::packet::Packet;
use meshcore::rng::Rng;

use crate::ext::MAINTENANCE_IDLE;
use crate::ext::contention::{ContentionTracker, packet_hash32};
use crate::ext::flood_retry::FloodRetry;
use crate::ext::lbt_backoff::{forward_delay_ms, lbt_draw_ms, lbt_window_ms};
use crate::prefs::NodePrefs;

/// The prefs-derived values the policy reads on every hook call.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ZcPolicyConfig {
    /// Duty cycle in percent: `(100 / (airtime_factor + 1) + 0.5) as u8`.
    pub duty_pct: u8,
    /// RSSI threshold for the interference check.
    pub interference_threshold: i16,
    /// Inclusive range of the initial flood jitter in ms: companion `Some((20, 150))`, servers
    /// `None`.
    pub initial_flood_jitter: Option<(u32, u32)>,
    /// Resends of a sent packet that no neighbour was heard repeating (0 off).
    pub flood_retry: u8,
    /// Wait before such a resend, in ms; 0 derives it from the packet's airtime.
    pub flood_retry_wait_ms: u16,
    /// Seconds a packet may be held back by listen-before-talk before it is sent without the
    /// channel check (`cad.ceiling`); 0 never.
    pub lbt_ceiling_s: u8,
}

impl ZcPolicyConfig {
    /// Derives the config from `p`.
    pub fn from_prefs(p: &NodePrefs, initial_flood_jitter: Option<(u32, u32)>) -> Self {
        Self {
            duty_pct: (100.0 / (p.airtime_factor + 1.0) + 0.5) as u8,
            interference_threshold: i16::from(p.interference_threshold),
            initial_flood_jitter,
            flood_retry: p.flood_retry,
            flood_retry_wait_ms: p.flood_retry_wait,
            lbt_ceiling_s: p.cad_ceiling,
        }
    }
}

/// Where [`ZcPolicy`] reads its config. Read on every hook call, so prefs changes take effect
/// immediately.
pub trait ZcConfigSource {
    /// The current config.
    fn zc_config(&self) -> ZcPolicyConfig;

    /// Slots of a pool of `pool` packets that forwards never take ([`ForwardLimits::reserve`]):
    /// a quarter by default, 8 of the 32 every role has. That holds the frame being received, the
    /// answer to it (at most a path return, a reply and two ACKs), and an advert and telemetry of
    /// the node's own on top. The 24 slots left are 15 to 30 s of 100-byte packets back to back on
    /// the common presets (SF8 at 62.5 kHz to SF11 at 250 kHz), more than a working mesh has
    /// waiting. A role that sends more of its own, and for which forwarding is a side job, keeps
    /// more.
    fn forward_reserve(&self, pool: usize) -> usize {
        pool / 4
    }
}

impl<H: ChatHandler + ZcConfigSource, const C: usize, const CH: usize> ZcConfigSource
    for ChatMesh<H, C, CH>
{
    fn zc_config(&self) -> ZcPolicyConfig {
        self.handler().zc_config()
    }
    fn forward_reserve(&self, pool: usize) -> usize {
        self.handler().forward_reserve(pool)
    }
}

/// ZephCore policy around an inner handler.
#[derive(Debug)]
pub struct ZcPolicy<H> {
    inner: H,
    contention: ContentionTracker,
    /// The dispatcher reported TX starvation (an LBT refusal streak); the role relaxes CAD one
    /// step on its next step ([`take_cad_relax`](Self::take_cad_relax)).
    cad_relax_pending: bool,
    /// Resends of sent packets that were not heard repeated.
    retry: FloodRetry,
}

impl<H: MeshHandler + ZcConfigSource> ZcPolicy<H> {
    /// Wraps `inner` with a fresh contention tracker.
    pub const fn new(inner: H) -> Self {
        Self {
            inner,
            contention: ContentionTracker::new(),
            cad_relax_pending: false,
            retry: FloodRetry::new(),
        }
    }

    /// The inner handler.
    pub fn inner(&self) -> &H {
        &self.inner
    }

    /// The inner handler, mutably.
    pub fn inner_mut(&mut self) -> &mut H {
        &mut self.inner
    }

    /// Takes the starvation flag: true once per reported starvation. Only LBT refusals set it;
    /// a TX the gate refused ([`TxStartError::Blocked`](meshcore::radio::TxStartError::Blocked))
    /// is dropped by the dispatcher and never counts toward a streak.
    pub fn take_cad_relax(&mut self) -> bool {
        core::mem::take(&mut self.cad_relax_pending)
    }

    /// The flood resend tracker (its counters back `get flood.retry.stats`).
    pub fn flood_retry(&self) -> &FloodRetry {
        &self.retry
    }

    /// The flood resend tracker, mutably (`clear stats` resets its counters).
    pub fn flood_retry_mut(&mut self) -> &mut FloodRetry {
        &mut self.retry
    }

    /// The contention tracker.
    pub fn contention(&self) -> &ContentionTracker {
        &self.contention
    }
}

impl<H: MeshHandler + ZcConfigSource> ZcPolicy<H> {
    /// `Mesh::computeForwardDelay`: one slot draw, counted from the end of the reception that
    /// carried the packet, so every node that heard it draws from the same instant.
    fn compute_forward_delay(&self, ctx: &mut MeshCtx<'_>) -> u32 {
        let slot = ctx.lbt_slot_ms();
        let draw = lbt_draw_ms(ctx.rng(), slot, self.contention.window_slots());
        forward_delay_ms(draw, ctx.ms_since_rx_end())
    }

    /// Stops the resends of the packets `pick` takes, and drops their copies from the outbound
    /// queue ([`FloodRetry::forget`]). `sending`: a packet is on the air.
    pub(crate) fn forget_resends(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        sending: bool,
        pick: &dyn Fn(&Packet) -> bool,
    ) {
        self.retry
            .forget(sending, pick, &mut |p| match queued_index(ctx, p) {
                Some(i) => ctx.remove_outbound(i),
                None => false,
            });
    }

    /// Drives the resend tracker: arms new entries, withdraws queued resends whose echo was
    /// heard, reaps resends that vanished unreported, and queues the resends that are due.
    fn flood_retry_maintenance(&mut self, ctx: &mut MeshCtx<'_>) {
        let now = ctx.millis();
        let wait = self.inner.zc_config().flood_retry_wait_ms;
        self.retry.arm(now, wait, &|len| ctx.airtime_ms(len));
        self.retry
            .take_cancels(now, &mut |p| match queued_index(ctx, p) {
                Some(i) => ctx.remove_outbound(i),
                None => false,
            });
        self.retry
            .take_stale(now, &mut |p| queued_index(ctx, p).is_some());
        while let Some(p) = self.retry.take_due(now, ctx.outbound_total()) {
            let Some(h) = ctx.obtain_new_packet() else {
                // No free packet: drop this resend (counted as skipped).
                self.retry.on_tx_fail(&p);
                break;
            };
            ctx.packet_mut(&h).clone_from(&p);
            let airtime = ctx.airtime_ms(p.raw_len());
            let prio = if p.is_route_flood() {
                p.path_hash_count().max(1)
            } else {
                0
            };
            let delay = 20 + ctx.rng().next_int(0, airtime.saturating_add(1));
            // The packet has been on the air once already, so a resend gets no more than a
            // forward does, whoever sent it first.
            if !ctx.send_forward(h, prio, delay) {
                self.retry.on_tx_fail(&p);
                break;
            }
        }
    }
}

/// Index of `p` in the outbound queue, if it is still queued.
fn queued_index(ctx: &MeshCtx<'_>, p: &Packet) -> Option<usize> {
    (0..ctx.outbound_total()).find(|&i| ctx.outbound_packet(i).is_some_and(|q| q == p))
}

/// Length of the duty-cycle window in ms (`getDutyCycleWindowMs`).
const DUTY_WINDOW_MS: u32 = 3_600_000;
/// LBT starvation window in ms (`getTxStarvationDuration`).
const TX_STARVATION_MS: u32 = 60_000;
/// Shortest time the radio may look busy, with no reception ending, before it is recovered.
const RX_STUCK_MIN_MS: u32 = 10_000;

/// How long a forward may wait past the time it was due before it is dropped: 30 minutes.
///
/// This only clears out what is stuck: `forward_reserve` is what keeps places free for reception
/// and for the node's own replies. So it is longer than the waits a working mesh causes:
/// - Duty cycle: an exhausted budget opens again once half a full packet's airtime is refilled. The
///   longest such wait is at a 1 % limit on SF12 at 62.5 kHz: 24 minutes. At the default 10 % it is
///   2.4 minutes.
/// - Lost rounds: on that preset a full packet lasts 19 to 29 s and the widest draw (64 slots of
///   266 ms) 17 s, so a forward can lose a few dozen rounds in a row to full packets.
///
/// It covers one such budget wait, not two: with several long forwards queued on a spent 1 % budget
/// at SF12, the later ones can still run out of time.
const FORWARD_MAX_WAIT_MS: u32 = 30 * 60 * 1000;

// A hook this wrapper does not name would silently get the trait's default, not the role's answer.
// Without `crypto-v2` it leaves out `accept_envelope` on purpose (see there).
#[cfg_attr(feature = "crypto-v2", deny(clippy::missing_trait_methods))]
impl<H: MeshHandler + ZcConfigSource> MeshHandler for ZcPolicy<H> {
    // ---- wrapper owns: dispatcher policy ----
    fn rx_delay_ms(&self, _score: f32, _airtime_ms: u32) -> u32 {
        0
    }
    fn cad_fail_retry_delay_ms(&self, rng: &mut dyn Rng, lbt_slot_ms: u32) -> u32 {
        lbt_draw_ms(rng, lbt_slot_ms, self.contention.window_slots())
    }
    fn lbt_window_ms(&self, lbt_slot_ms: u32) -> u32 {
        lbt_window_ms(lbt_slot_ms, self.contention.window_slots())
    }
    fn cad_fail_max_duration_ms(&self) -> u32 {
        4_000
    }
    fn rx_stuck_duration_ms(&self, mtu_airtime_ms: u32) -> Option<u32> {
        // Dispatcher::getRxStuckDuration
        Some(mtu_airtime_ms.saturating_mul(3).max(RX_STUCK_MIN_MS))
    }
    fn lbt_ceiling_ms(&self) -> u32 {
        u32::from(self.inner.zc_config().lbt_ceiling_s) * 1000
    }
    fn interference_threshold(&self) -> i16 {
        self.inner.zc_config().interference_threshold
    }
    fn duty_cycle(&self) -> DutyCycle {
        DutyCycle::Percent {
            pct: self.inner.zc_config().duty_pct,
            // As ZephCore since 1.19.2: a relayed request, which anyone can send, waits for budget.
            admin_exempt: AdminExempt::Local,
        }
    }
    fn duty_cycle_window_ms(&self) -> u32 {
        DUTY_WINDOW_MS
    }
    fn lbt_refusal(&self) -> LbtRefusal {
        LbtRefusal::Requeue
    }
    fn tx_starvation_ms(&self) -> Option<u32> {
        Some(TX_STARVATION_MS)
    }
    fn on_tx_starvation(&mut self, streak_ms: u32) {
        self.cad_relax_pending = true;
        self.inner.on_tx_starvation(streak_ms);
    }
    fn airtime_accounting(&self) -> AirtimeAccounting {
        AirtimeAccounting::Reported
    }
    fn deadline_maintenance(&self) -> bool {
        true
    }
    /// Not ZephCore's: there forwards may fill the pool and wait forever.
    fn forward_limits(&self, pool: usize) -> ForwardLimits {
        ForwardLimits {
            max_wait_ms: FORWARD_MAX_WAIT_MS,
            reserve: u8::try_from(self.inner.forward_reserve(pool)).unwrap_or(u8::MAX),
        }
    }

    // ---- wrapper owns: delays ----
    fn retransmit_delay_ms(&mut self, ctx: &mut MeshCtx<'_>, _p: &Packet) -> u32 {
        self.compute_forward_delay(ctx)
    }
    fn direct_retransmit_delay_ms(&mut self, ctx: &mut MeshCtx<'_>, _p: &Packet) -> u32 {
        self.compute_forward_delay(ctx)
    }
    fn initial_flood_jitter_ms(&mut self, ctx: &mut MeshCtx<'_>, _p: &Packet) -> u32 {
        match self.inner.zc_config().initial_flood_jitter {
            Some((lo, hi)) => ctx.rng().next_int(lo, hi.saturating_add(1)),
            None => 0,
        }
    }

    // ---- straight to inner ----
    fn filter_recv_flood(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> bool {
        self.inner.filter_recv_flood(ctx, p)
    }
    fn allow_packet_forward(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> bool {
        self.inner.allow_packet_forward(ctx, p)
    }
    fn extra_ack_transmit_count(&self) -> u8 {
        self.inner.extra_ack_transmit_count()
    }
    fn mac_fail_throttle(&self) -> bool {
        self.inner.mac_fail_throttle()
    }

    // ---- composed: wrapper first, then inner ----
    fn on_flood_heard(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        let h = packet_hash32(p);
        self.contention.record_dupe_if_tracked(h, ctx.millis());
        self.inner.on_flood_heard(ctx, p);
    }
    fn on_duplicate_heard(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.inner.on_duplicate_heard(ctx, p);
    }
    fn on_forward_queued(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.contention
            .track_retransmit(packet_hash32(p), ctx.millis());
        self.inner.on_forward_queued(ctx, p);
    }
    fn ms_until_maintenance(&self, now: u32) -> Option<u32> {
        let t = self.contention.ms_until_next_tick(now);
        let own = match (
            (t != MAINTENANCE_IDLE).then_some(t),
            self.retry.ms_until_due(now),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match (own, self.inner.ms_until_maintenance(now)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    fn on_maintenance(&mut self, ctx: &mut MeshCtx<'_>) {
        self.contention.tick(ctx.millis());
        self.flood_retry_maintenance(ctx);
        self.inner.on_maintenance(ctx);
    }

    fn search_peers_by_hash(
        &mut self,
        self_id: &LocalIdentity,
        hash: u8,
        out: &mut Vec<u16, MAX_SEARCH_RESULTS>,
    ) {
        self.inner.search_peers_by_hash(self_id, hash, out);
    }
    fn peer_shared_secret(&mut self, self_id: &LocalIdentity, idx: u16, out: &mut [u8; 32]) {
        self.inner.peer_shared_secret(self_id, idx, out);
    }
    fn search_channels_by_hash(&mut self, hash: u8, out: &mut Vec<GroupChannel, MAX_HASH_MATCHES>) {
        self.inner.search_channels_by_hash(hash, out);
    }
    // The envelope policy is the role's: forwarded only where a role can choose another
    // envelope (experimental `crypto-v2`). Without it the default here (V1 only) is what every
    // role answers anyway.
    #[cfg(feature = "crypto-v2")]
    fn accept_envelope(
        &mut self,
        from: meshcore::mesh::EnvelopePeer<'_>,
        env: meshcore::envelope::Envelope,
    ) -> bool {
        self.inner.accept_envelope(from, env)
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
        self.inner
            .on_peer_data_recv(ctx, p, ty, sender, secret, data);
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
        self.inner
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
        self.inner.on_advert_recv(ctx, p, id, ts, app_data);
    }
    fn on_anon_data_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        secret: &[u8; 32],
        sender: &Identity,
        data: &[u8],
    ) {
        self.inner.on_anon_data_recv(ctx, p, secret, sender, data);
    }
    fn on_group_data_recv(
        &mut self,
        ctx: &mut MeshCtx<'_>,
        p: &Packet,
        ty: u8,
        ch: &GroupChannel,
        data: &[u8],
    ) {
        self.inner.on_group_data_recv(ctx, p, ty, ch, data);
    }
    fn on_ack_recv(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet, ack: u32) -> bool {
        self.inner.on_ack_recv(ctx, p, ack)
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
        self.inner
            .on_trace_recv(ctx, p, tag, auth, flags, snrs, hashes);
    }
    fn on_control_data_recv(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.inner.on_control_data_recv(ctx, p);
    }
    fn on_raw_data_recv(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) {
        self.inner.on_raw_data_recv(ctx, p);
    }

    fn log_rx_raw(&mut self, snr: f32, rssi: f32, raw: &[u8]) {
        self.inner.log_rx_raw(snr, rssi, raw);
    }
    fn log_rx(&mut self, p: &Packet, len: usize, score: f32) {
        self.retry.on_rx(p);
        self.inner.log_rx(p, len, score);
    }
    fn log_tx(&mut self, p: &Packet, len: usize) {
        self.retry.on_tx(p, self.inner.zc_config().flood_retry);
        self.inner.log_tx(p, len);
    }
    fn log_tx_fail(&mut self, p: &Packet, len: usize) {
        self.retry.on_tx_fail(p);
        self.inner.log_tx_fail(p, len);
    }
    fn log_tx_requeued(&mut self, p: &Packet, len: usize) {
        // Still queued and may yet be sent: the tracker keeps waiting for its TX report.
        self.inner.log_tx_requeued(p, len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_from_default_prefs() {
        let p = NodePrefs::default();
        let c = ZcPolicyConfig::from_prefs(&p, Some((20, 150)));
        // airtime_factor 9.0 -> 10 % duty cycle.
        assert_eq!(c.duty_pct, 10);
        assert_eq!(c.interference_threshold, 0);
        assert_eq!(c.initial_flood_jitter, Some((20, 150)));
    }

    fn duty(airtime_factor: f32) -> u8 {
        let p = NodePrefs {
            airtime_factor,
            ..NodePrefs::default()
        };
        ZcPolicyConfig::from_prefs(&p, None).duty_pct
    }

    #[test]
    fn config_duty_rounds_to_nearest() {
        assert_eq!(duty(1.0), 50);
        assert_eq!(duty(2.0), 33); // 33.33 %
        assert_eq!(duty(0.0), 100);
    }

    #[test]
    fn config_interference_threshold_widens() {
        let p = NodePrefs {
            interference_threshold: 255,
            ..NodePrefs::default()
        };
        assert_eq!(
            ZcPolicyConfig::from_prefs(&p, None).interference_threshold,
            255
        );
    }

    // ---- the hooks ----

    use meshcore::mesh::Mesh;

    use crate::testkit::{QueueRadio, Rig, XorShiftRng};

    #[derive(Debug, Default)]
    struct Probe {
        cfg: Option<ZcPolicyConfig>,
        calls: std::vec::Vec<&'static str>,
        maint: Option<u32>,
    }

    impl ZcConfigSource for Probe {
        fn zc_config(&self) -> ZcPolicyConfig {
            self.cfg.unwrap_or(ZcPolicyConfig {
                duty_pct: 10,
                interference_threshold: 3,
                initial_flood_jitter: None,
                flood_retry: 0,
                flood_retry_wait_ms: 0,
                lbt_ceiling_s: 15,
            })
        }
    }

    impl MeshHandler for Probe {
        fn rx_delay_ms(&self, _s: f32, _a: u32) -> u32 {
            999 // must be ignored: the wrapper owns it
        }
        fn on_flood_heard(&mut self, _c: &mut MeshCtx<'_>, _p: &Packet) {
            self.calls.push("flood_heard");
        }
        fn on_forward_queued(&mut self, _c: &mut MeshCtx<'_>, _p: &Packet) {
            self.calls.push("forward_queued");
        }
        fn on_maintenance(&mut self, _c: &mut MeshCtx<'_>) {
            self.calls.push("maintenance");
        }
        fn ms_until_maintenance(&self, _now: u32) -> Option<u32> {
            self.maint
        }
        fn on_tx_starvation(&mut self, _s: u32) {
            self.calls.push("starved");
        }
        fn allow_packet_forward(&mut self, _c: &mut MeshCtx<'_>, _p: &Packet) -> bool {
            true
        }
        fn extra_ack_transmit_count(&self) -> u8 {
            2
        }
    }

    #[test]
    fn wrapper_owns_the_dispatcher_policy() {
        use meshcore::dispatcher::{AirtimeAccounting, DutyCycle, LbtRefusal};
        let mut zc = ZcPolicy::new(Probe::default());
        assert_eq!(zc.rx_delay_ms(0.1, 500), 0);
        assert_eq!(zc.cad_fail_max_duration_ms(), 4_000);
        assert_eq!(zc.interference_threshold(), 3);
        assert_eq!(
            zc.duty_cycle(),
            DutyCycle::Percent {
                pct: 10,
                admin_exempt: AdminExempt::Local
            }
        );
        assert_eq!(zc.duty_cycle_window_ms(), 3_600_000);
        assert_eq!(zc.lbt_refusal(), LbtRefusal::Requeue);
        assert_eq!(zc.tx_starvation_ms(), Some(60_000));
        assert_eq!(zc.airtime_accounting(), AirtimeAccounting::Reported);
        assert!(zc.deadline_maintenance());
        assert_eq!(zc.extra_ack_transmit_count(), 2); // straight to inner
        let mut rng = XorShiftRng(5);
        for _ in 0..50 {
            let d = zc.cad_fail_retry_delay_ms(&mut rng, 12);
            assert!(d.is_multiple_of(12) && (12..=192).contains(&d), "{d}");
            // Unknown slot width: 10 ms slots.
            let d = zc.cad_fail_retry_delay_ms(&mut rng, 0);
            assert!(d.is_multiple_of(10) && (10..=160).contains(&d), "{d}");
        }
        assert_eq!(zc.rx_stuck_duration_ms(500), Some(10_000));
        assert_eq!(zc.rx_stuck_duration_ms(4_000), Some(12_000));
        assert_eq!(zc.rx_stuck_duration_ms(u32::MAX), Some(u32::MAX));
        assert_eq!(zc.lbt_ceiling_ms(), 15_000);
        // Prefs changes apply at once.
        zc.inner_mut().cfg = Some(ZcPolicyConfig {
            duty_pct: 50,
            interference_threshold: -90,
            initial_flood_jitter: None,
            flood_retry: 0,
            flood_retry_wait_ms: 0,
            lbt_ceiling_s: 15,
        });
        assert_eq!(zc.interference_threshold(), -90);
        assert!(!zc.take_cad_relax(), "nothing reported yet");
        zc.on_tx_starvation(61_000);
        assert_eq!(zc.inner().calls, ["starved"]);
        // The role takes the flag once and relaxes CAD on its next step.
        assert!(zc.take_cad_relax());
        assert!(!zc.take_cad_relax());
    }

    fn flood_packet(tag: u8) -> Packet {
        let mut p = Packet::new();
        p.header =
            (meshcore::consts::PAYLOAD_TYPE_GRP_TXT << 2) | meshcore::consts::ROUTE_TYPE_FLOOD;
        p.payload[..4].copy_from_slice(&[tag, 1, 2, 3]);
        p.payload_len = 4;
        p
    }

    #[test]
    fn hooks_compose_wrapper_first_then_inner_and_jitter_comes_from_config() {
        let mut zc = ZcPolicy::new(Probe {
            maint: Some(40),
            cfg: Some(ZcPolicyConfig {
                duty_pct: 10,
                interference_threshold: 0,
                initial_flood_jitter: Some((20, 150)),
                flood_retry: 0,
                flood_retry_wait_ms: 0,
                lbt_ceiling_s: 15,
            }),
            ..Probe::default()
        });
        let mut rig = Rig::new();
        let mut mesh =
            Mesh::<QueueRadio<4>>::new(QueueRadio::new(), LocalIdentity::from_seed(&[1; 32]), 0);
        let mut sys = rig.sys();
        let p = flood_packet(9);
        mesh.with_ctx(&mut zc, &mut sys.env, |zc, ctx| {
            // A forwarded flood is tracked, so its duplicate counts and the inner sees both.
            zc.on_forward_queued(ctx, &p);
            zc.on_flood_heard(ctx, &p);
            zc.on_maintenance(ctx);
            for _ in 0..100 {
                let j = zc.initial_flood_jitter_ms(ctx, &p);
                assert!((20..=150).contains(&j), "{j}");
            }
        });
        assert_eq!(
            zc.inner().calls,
            ["forward_queued", "flood_heard", "maintenance"]
        );
        assert!(zc.contention().ms_until_next_tick(0) != crate::ext::MAINTENANCE_IDLE);
        // The earlier of the wrapper's own tick and the inner's deadline.
        let own = zc.contention().ms_until_next_tick(0);
        assert_eq!(zc.ms_until_maintenance(0), Some(own.min(40)));
        // No inner deadline: the wrapper's alone; none at all: None.
        let fresh = ZcPolicy::new(Probe::default());
        assert_eq!(fresh.ms_until_maintenance(0), None);
    }

    #[test]
    fn forwards_draw_slots_from_the_reception_end() {
        let mut zc = ZcPolicy::new(Probe::default());
        let mut rig = Rig::new();
        rig.clock.set(5_000);
        let mut radio = QueueRadio::new();
        radio.lbt_slot_ms = 12;
        let mut mesh = Mesh::<QueueRadio<4>>::new(radio, LocalIdentity::from_seed(&[1; 32]), 5_000);
        let p = flood_packet(1);
        let mut draw = |zc: &mut ZcPolicy<Probe>, rx_end: u32| {
            mesh.radio().rx_end_ms = rx_end;
            let mut sys = rig.sys();
            mesh.with_ctx(zc, &mut sys.env, |zc, ctx| {
                assert_eq!(zc.initial_flood_jitter_ms(ctx, &p), 0);
                [
                    zc.retransmit_delay_ms(ctx, &p),
                    zc.direct_retransmit_delay_ms(ctx, &p),
                ]
            })
        };
        for _ in 0..50 {
            for d in draw(&mut zc, 0) {
                assert!(d.is_multiple_of(12) && (12..=192).contains(&d), "{d}");
            }
            // The reception ended 20 ms ago: that much of the draw has passed already.
            for d in draw(&mut zc, 4_980) {
                assert!(d == 1 || (d + 20).is_multiple_of(12), "{d}");
                assert!((1..=172).contains(&d), "{d}");
            }
        }
    }

    /// The dispatcher caps a paused backoff with this, so no draw may exceed it.
    #[test]
    fn lbt_window_is_the_widest_draw() {
        let zc = ZcPolicy::new(Probe::default());
        let mut rng = crate::testkit::XorShiftRng(3);
        // An unknown slot counts 10 ms.
        for (slot, window) in [(12, 192), (0, 160), (1, 16)] {
            assert_eq!(MeshHandler::lbt_window_ms(&zc, slot), window);
            let widest = (0..500).map(|_| zc.cad_fail_retry_delay_ms(&mut rng, slot));
            assert_eq!(widest.max(), Some(window));
        }
    }

    /// Forwards are limited in production, by the size of the pool the role runs on.
    #[test]
    fn production_limits_what_forwards_take() {
        let zc = ZcPolicy::new(Probe::default());
        let l = zc.forward_limits(32);
        assert_eq!((l.max_wait_ms, l.reserve), (1_800_000, 8));
        assert_eq!(zc.forward_limits(4).reserve, 1);
        assert_eq!(zc.forward_limits(usize::MAX).reserve, u8::MAX);
    }

    /// A resend is a repeat: it takes no slot of the reserve, and one refused is given up.
    #[test]
    fn a_resend_is_queued_as_a_forward() {
        let mut zc = ZcPolicy::new(Probe {
            cfg: retry_cfg(1, 500),
            ..Probe::default()
        });
        let mut rig = Rig::new();
        let mut mesh = new_mesh();
        let p = flood_packet(6);
        zc.log_tx(&p, p.raw_len());
        for _ in 0..2 {
            let mut sys = rig.sys();
            mesh.with_ctx(&mut zc, &mut sys.env, |zc, ctx| zc.on_maintenance(ctx));
            rig.clock.advance(500);
        }
        let pool = mesh.dispatcher().pool();
        assert_eq!(pool.outbound_total(), 1);
        assert!(pool.outbound_is_forward(0));
    }

    #[test]
    fn a_heard_copy_leaves_the_queued_forward_where_it_is() {
        let mut zc = ZcPolicy::new(Probe::default());
        let mut rig = Rig::new();
        let mut mesh = new_mesh();
        let p = flood_packet(1);
        queue(&mut zc, &mut rig, &mut mesh, &p, 40);
        let mut sys = rig.sys();
        mesh.with_ctx(&mut zc, &mut sys.env, |zc, ctx| {
            zc.on_forward_queued(ctx, &p);
            zc.on_flood_heard(ctx, &p);
        });
        run(&mut zc, &mut rig, &mut mesh, 40);
        assert!(mesh.radio().tx_log.is_empty());
        run(&mut zc, &mut rig, &mut mesh, 2);
        assert_eq!(mesh.radio().tx_log.len(), 1);
        assert_eq!(
            zc.contention
                .extract_dupe_count(packet_hash32(&p))
                .map(u32::from),
            Some(1)
        );
    }

    #[test]
    fn the_ceiling_sends_a_long_refused_packet_without_lbt() {
        let mut zc = ZcPolicy::new(Probe {
            cfg: Some(ZcPolicyConfig {
                lbt_ceiling_s: 5,
                ..retry_cfg(0, 0).expect("a config")
            }),
            ..Probe::default()
        });
        let mut rig = Rig::new();
        let mut mesh = new_mesh();
        mesh.radio().lbt_refuse = u32::MAX;
        queue(&mut zc, &mut rig, &mut mesh, &flood_packet(1), 0);
        run(&mut zc, &mut rig, &mut mesh, 4_999);
        assert!(mesh.radio().tx_log.is_empty());
        // At most one more retry draw past the ceiling.
        run(&mut zc, &mut rig, &mut mesh, 200);
        assert_eq!(mesh.radio().tx_log.len(), 1);
        assert_eq!(mesh.radio().no_lbt_sends, 1);
        assert_eq!(mesh.lbt_stats(rig.clock.0.get()).forced, 1);
    }

    fn retry_cfg(count: u8, wait_ms: u16) -> Option<ZcPolicyConfig> {
        Some(ZcPolicyConfig {
            duty_pct: 100,
            interference_threshold: 0,
            initial_flood_jitter: None,
            flood_retry: count,
            flood_retry_wait_ms: wait_ms,
            lbt_ceiling_s: 15,
        })
    }

    fn with_hops(mut p: Packet, hops: u8) -> Packet {
        p.path_len = hops;
        p
    }

    #[test]
    fn config_carries_the_flood_retry_prefs() {
        let p = NodePrefs {
            flood_retry: 2,
            flood_retry_wait: 1500,
            ..NodePrefs::default()
        };
        let c = ZcPolicyConfig::from_prefs(&p, None);
        assert_eq!(c.lbt_ceiling_s, 15);
        assert_eq!((c.flood_retry, c.flood_retry_wait_ms), (2, 1500));
    }

    #[test]
    fn unechoed_flood_is_resent_once_after_the_wait() {
        let mut zc = ZcPolicy::new(Probe {
            cfg: retry_cfg(1, 1000),
            ..Probe::default()
        });
        let mut rig = Rig::new();
        let mut mesh =
            Mesh::<QueueRadio<4>>::new(QueueRadio::new(), LocalIdentity::from_seed(&[1; 32]), 0);
        let p = flood_packet(7);
        zc.log_tx(&p, p.raw_len());
        // Arming is asked for at once.
        assert_eq!(zc.ms_until_maintenance(0), Some(0));
        {
            let mut sys = rig.sys();
            mesh.with_ctx(&mut zc, &mut sys.env, |zc, ctx| zc.on_maintenance(ctx));
        }
        let t0 = rig.clock.0.get();
        assert_eq!(zc.ms_until_maintenance(t0), Some(1000));
        rig.clock.advance(999);
        {
            let mut sys = rig.sys();
            mesh.with_ctx(&mut zc, &mut sys.env, |zc, ctx| {
                zc.on_maintenance(ctx);
                assert_eq!(ctx.outbound_total(), 0, "not due yet");
            });
        }
        rig.clock.advance(1);
        {
            let mut sys = rig.sys();
            mesh.with_ctx(&mut zc, &mut sys.env, |zc, ctx| {
                zc.on_maintenance(ctx);
                assert_eq!(ctx.outbound_total(), 1);
                assert_eq!(ctx.outbound_packet(0), Some(&p));
            });
        }
        assert_eq!(zc.flood_retry().stats().resent, 1);
        // The resend went out: the last watch, then nothing more.
        zc.log_tx(&p, p.raw_len());
        assert_eq!(zc.flood_retry().stats().tracked, 1);
        assert_eq!(
            zc.ms_until_maintenance(rig.clock.0.get()),
            Some(0),
            "final watch to arm"
        );
        let maint = |zc: &mut ZcPolicy<Probe>, rig: &mut Rig, mesh: &mut Mesh<QueueRadio<4>>| {
            let mut sys = rig.sys();
            mesh.with_ctx(zc, &mut sys.env, |zc, ctx| {
                zc.on_maintenance(ctx);
                ctx.outbound_total()
            })
        };
        assert_eq!(maint(&mut zc, &mut rig, &mut mesh), 1);
        let t1 = rig.clock.0.get();
        assert_eq!(
            zc.flood_retry().ms_until_due(t1),
            Some(1000),
            "final watch armed"
        );
        rig.clock.advance(1000);
        assert_eq!(maint(&mut zc, &mut rig, &mut mesh), 1, "no second resend");
        assert_eq!(zc.flood_retry().stats().resent, 1);
        assert_eq!(
            zc.flood_retry().ms_until_due(t1 + 1000),
            None,
            "slot closed"
        );
        // The inner handler still sees every maintenance pass.
        assert_eq!(zc.inner().calls, ["maintenance"; 5]);
    }

    #[test]
    fn echo_heard_while_the_resend_is_queued_withdraws_it() {
        let mut zc = ZcPolicy::new(Probe {
            cfg: retry_cfg(1, 500),
            ..Probe::default()
        });
        let mut rig = Rig::new();
        let mut mesh =
            Mesh::<QueueRadio<4>>::new(QueueRadio::new(), LocalIdentity::from_seed(&[1; 32]), 0);
        let p = flood_packet(3);
        zc.log_tx(&p, p.raw_len());
        let pass = |zc: &mut ZcPolicy<Probe>, rig: &mut Rig, mesh: &mut Mesh<QueueRadio<4>>| {
            let mut sys = rig.sys();
            mesh.with_ctx(zc, &mut sys.env, |zc, ctx| {
                zc.on_maintenance(ctx);
                ctx.outbound_total()
            })
        };
        assert_eq!(pass(&mut zc, &mut rig, &mut mesh), 0);
        rig.clock.advance(500);
        assert_eq!(pass(&mut zc, &mut rig, &mut mesh), 1, "resend queued");
        // A neighbour repeats the original (one more hop) before the resend leaves.
        zc.log_rx(&with_hops(p.clone(), 1), 0, 0.0);
        assert_eq!(zc.ms_until_maintenance(rig.clock.0.get()), Some(0));
        assert_eq!(pass(&mut zc, &mut rig, &mut mesh), 0, "resend withdrawn");
        let s = zc.flood_retry().stats();
        assert_eq!((s.resent, s.rescued, s.echoed), (1, 1, 0));
        assert_eq!(zc.ms_until_maintenance(rig.clock.0.get()), None);
    }

    #[test]
    fn echo_before_the_wait_and_retry_off_send_nothing() {
        let mut zc = ZcPolicy::new(Probe {
            cfg: retry_cfg(3, 0),
            ..Probe::default()
        });
        let p = flood_packet(4);
        zc.log_tx(&p, p.raw_len());
        // Same hop count is not an echo; one more is.
        zc.log_rx(&p, 0, 0.0);
        assert_eq!(zc.flood_retry().stats().echoed, 0);
        zc.log_rx(&with_hops(p.clone(), 2), 0, 0.0);
        assert_eq!(zc.flood_retry().stats().echoed, 1);
        assert_eq!(zc.ms_until_maintenance(0), None);
        // A failed TX of an untracked packet changes nothing.
        zc.log_tx_fail(&p, p.raw_len());
        assert_eq!(zc.flood_retry().stats().skipped, 0);

        zc.inner_mut().cfg = retry_cfg(0, 0);
        zc.log_tx(&flood_packet(5), 10);
        assert_eq!(zc.flood_retry().stats().tracked, 1, "off tracks nothing");
        assert_eq!(zc.ms_until_maintenance(0), None);
        zc.flood_retry_mut().reset_stats();
        assert_eq!(zc.flood_retry().stats(), Default::default());
    }

    type TestMesh = Mesh<QueueRadio<8>>;

    fn new_mesh() -> TestMesh {
        Mesh::new(QueueRadio::new(), LocalIdentity::from_seed(&[1; 32]), 0)
    }

    /// Queues `p` as an own packet with `delay_ms`.
    fn queue(zc: &mut ZcPolicy<Probe>, rig: &mut Rig, mesh: &mut TestMesh, p: &Packet, delay: u32) {
        let mut sys = rig.sys();
        mesh.with_ctx(zc, &mut sys.env, |_, ctx| {
            let h = ctx.obtain_new_packet().expect("free packet");
            ctx.packet_mut(&h).clone_from(p);
            ctx.send_packet(h, 1, delay);
        });
    }

    /// Runs the mesh as a role does (poll, maintenance when asked, poll), 1 ms a step.
    fn run(zc: &mut ZcPolicy<Probe>, rig: &mut Rig, mesh: &mut TestMesh, ms: u32) {
        for _ in 0..ms {
            let now = rig.clock.0.get();
            let mut sys = rig.sys();
            mesh.poll(zc, &mut sys.env);
            if mesh.ms_until_maintenance(zc, now) == Some(0) {
                mesh.maintenance(zc, &mut sys.env);
                mesh.poll(zc, &mut sys.env);
            }
            rig.clock.advance(1);
        }
    }

    #[test]
    fn lbt_requeue_of_a_resend_keeps_the_slot_and_the_cap() {
        let mut zc = ZcPolicy::new(Probe {
            cfg: retry_cfg(1, 500),
            ..Probe::default()
        });
        let mut rig = Rig::new();
        let mut mesh = new_mesh();
        let p = flood_packet(11);
        queue(&mut zc, &mut rig, &mut mesh, &p, 0);
        run(&mut zc, &mut rig, &mut mesh, 10);
        assert_eq!(mesh.radio().tx_log.len(), 1);
        // The resend's first start is refused by listen-before-talk and requeued.
        mesh.radio().lbt_refuse = 1;
        let mut waited = 0;
        while mesh.radio().tx_log.len() < 2 {
            assert!(waited < 5_000, "the resend was never sent");
            run(&mut zc, &mut rig, &mut mesh, 1);
            waited += 1;
        }
        assert_eq!(mesh.radio().lbt_refuse, 0, "the refusal happened");
        // Sent after the requeue: the same slot (no new tracking, no skip) is now on its
        // final watch.
        let s = zc.flood_retry().stats();
        assert_eq!((s.tracked, s.resent, s.skipped), (1, 1, 0));
        let t = rig.clock.0.get();
        assert!(
            zc.flood_retry().ms_until_due(t).is_some(),
            "final watch open"
        );
        run(&mut zc, &mut rig, &mut mesh, 5_000);
        assert_eq!(mesh.radio().tx_log.len(), 2, "one resend only");
        let s = zc.flood_retry().stats();
        assert_eq!((s.tracked, s.resent, s.skipped), (1, 1, 0));
        // The final watch ran out: nothing tracked, nothing more sent.
        assert_eq!(zc.flood_retry().ms_until_due(rig.clock.0.get()), None);
        run(&mut zc, &mut rig, &mut mesh, 5_000);
        assert_eq!(mesh.radio().tx_log.len(), 2);
    }

    #[test]
    fn busy_queue_at_the_deadline_skips_the_resend() {
        let mut zc = ZcPolicy::new(Probe {
            cfg: retry_cfg(2, 500),
            ..Probe::default()
        });
        let mut rig = Rig::new();
        let mut mesh = new_mesh();
        let p = flood_packet(12);
        queue(&mut zc, &mut rig, &mut mesh, &p, 0);
        run(&mut zc, &mut rig, &mut mesh, 10);
        // Two other packets wait far in the future.
        queue(&mut zc, &mut rig, &mut mesh, &flood_packet(13), 100_000);
        queue(&mut zc, &mut rig, &mut mesh, &flood_packet(14), 100_000);
        run(&mut zc, &mut rig, &mut mesh, 2_000);
        let s = zc.flood_retry().stats();
        assert_eq!((s.tracked, s.resent, s.skipped), (1, 0, 1));
        assert_eq!(mesh.radio().tx_log.len(), 1);
        assert_eq!(
            zc.flood_retry().ms_until_due(rig.clock.0.get()),
            None,
            "slot dropped"
        );
    }

    #[test]
    fn no_free_packet_at_the_deadline_skips_the_resend() {
        let mut zc = ZcPolicy::new(Probe {
            cfg: retry_cfg(1, 500),
            ..Probe::default()
        });
        let mut rig = Rig::new();
        let mut mesh = new_mesh();
        let p = flood_packet(15);
        zc.log_tx(&p, p.raw_len());
        let mut sys = rig.sys();
        mesh.with_ctx(&mut zc, &mut sys.env, |zc, ctx| zc.on_maintenance(ctx));
        rig.clock.advance(500);
        let mut sys = rig.sys();
        mesh.with_ctx(&mut zc, &mut sys.env, |zc, ctx| {
            let mut held = std::vec::Vec::new();
            while let Some(h) = ctx.obtain_new_packet() {
                held.push(h);
            }
            zc.on_maintenance(ctx);
            assert_eq!(ctx.outbound_total(), 0);
            for h in held {
                ctx.release(h);
            }
        });
        let s = zc.flood_retry().stats();
        assert_eq!((s.resent, s.skipped), (1, 1));
        assert_eq!(zc.flood_retry().ms_until_due(500), None);
    }

    #[test]
    fn echo_with_the_resend_already_on_air_is_absorbed_not_tracked_again() {
        let mut zc = ZcPolicy::new(Probe {
            cfg: retry_cfg(3, 500),
            ..Probe::default()
        });
        let mut rig = Rig::new();
        let mut mesh = new_mesh();
        let p = flood_packet(16);
        zc.log_tx(&p, p.raw_len());
        let maint = |zc: &mut ZcPolicy<Probe>, rig: &mut Rig, mesh: &mut TestMesh| {
            let mut sys = rig.sys();
            mesh.with_ctx(zc, &mut sys.env, |zc, ctx| {
                zc.on_maintenance(ctx);
                ctx.outbound_total()
            })
        };
        assert_eq!(maint(&mut zc, &mut rig, &mut mesh), 0);
        rig.clock.advance(500);
        assert_eq!(maint(&mut zc, &mut rig, &mut mesh), 1, "resend queued");
        // The dispatcher takes it off the queue to transmit it.
        {
            let mut sys = rig.sys();
            mesh.with_ctx(&mut zc, &mut sys.env, |_, ctx| {
                assert!(ctx.remove_outbound(0))
            });
        }
        // The echo arrives while it is on air, then the TX completes.
        zc.log_rx(&with_hops(p.clone(), 1), 0, 0.0);
        assert_eq!(maint(&mut zc, &mut rig, &mut mesh), 0);
        zc.log_tx(&p, p.raw_len());
        let s = zc.flood_retry().stats();
        assert_eq!((s.tracked, s.resent, s.rescued), (1, 1, 1));
        assert_eq!(zc.flood_retry().ms_until_due(rig.clock.0.get()), None);
    }
}
