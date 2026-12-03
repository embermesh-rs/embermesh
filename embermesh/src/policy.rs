//! ZephCore's dispatcher and mesh policy as a wrapper around a role's own handler.
//! The production version of the conformance scenario's `Node`.
//!
//! [`ZcPolicy`] owns the dispatcher policy and the adaptive delays, composes the contention hooks
//! with the inner handler, and forwards the rest.

use heapless::Vec;
use meshcore::chat::{ChatHandler, ChatMesh};
use meshcore::dispatcher::{AirtimeAccounting, DutyCycle, LbtRefusal};
use meshcore::identity::{GroupChannel, Identity, LocalIdentity};
use meshcore::mesh::{MAX_HASH_MATCHES, MAX_SEARCH_RESULTS, MeshCtx, MeshHandler};
use meshcore::packet::Packet;
use meshcore::rng::Rng;

use crate::ext::MAINTENANCE_IDLE;
use crate::ext::contention::{ContentionTracker, flood_jitter_max_ms, packet_hash32};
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
}

impl ZcPolicyConfig {
    /// Derives the config from `p`.
    pub fn from_prefs(p: &NodePrefs, initial_flood_jitter: Option<(u32, u32)>) -> Self {
        Self {
            duty_pct: (100.0 / (p.airtime_factor + 1.0) + 0.5) as u8,
            interference_threshold: i16::from(p.interference_threshold),
            initial_flood_jitter,
        }
    }
}

/// Where [`ZcPolicy`] reads its config. Read on every hook call, so prefs changes take effect
/// immediately.
pub trait ZcConfigSource {
    /// The current config.
    fn zc_config(&self) -> ZcPolicyConfig;
}

impl<H: ChatHandler + ZcConfigSource, const C: usize, const CH: usize> ZcConfigSource
    for ChatMesh<H, C, CH>
{
    fn zc_config(&self) -> ZcPolicyConfig {
        self.handler().zc_config()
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
}

impl<H: MeshHandler + ZcConfigSource> ZcPolicy<H> {
    /// Wraps `inner` with a fresh contention tracker.
    pub const fn new(inner: H) -> Self {
        Self {
            inner,
            contention: ContentionTracker::new(),
            cad_relax_pending: false,
        }
    }

    /// Wraps `inner` with an all-zero tracker, for a blank role in `.bss`.
    /// Call [`ContentionTracker::init_defaults`] on [`contention_mut`](Self::contention_mut)
    /// before use.
    pub const fn blank(inner: H) -> Self {
        Self {
            inner,
            contention: ContentionTracker::blank(),
            cad_relax_pending: false,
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

    /// The contention tracker.
    pub fn contention(&self) -> &ContentionTracker {
        &self.contention
    }

    /// The contention tracker, mutably.
    pub fn contention_mut(&mut self) -> &mut ContentionTracker {
        &mut self.contention
    }
}

impl<H: MeshHandler + ZcConfigSource> ZcPolicy<H> {
    /// ZephCore `Mesh::extendPendingRetransmit`: a duplicate of a flood we are about to
    /// retransmit was heard, so defer our copy.
    fn extend_pending_retransmit(&mut self, ctx: &mut MeshCtx<'_>, hash32: u32) {
        let now = ctx.millis();
        for i in 0..ctx.outbound_total() {
            let Some(p) = ctx.outbound_packet(i) else {
                continue;
            };
            if p.is_route_flood() && packet_hash32(p) == hash32 {
                let airtime = ctx.airtime_ms(p.raw_len());
                let delay = self.contention.reactive_headroom(hash32, airtime);
                if delay == 0 {
                    break;
                }
                ctx.reschedule_outbound(i, now.wrapping_add(u32::from(delay)));
                self.contention.add_reactive_extension(hash32, delay);
                break;
            }
        }
    }
}

/// Length of the duty-cycle window in ms (`getDutyCycleWindowMs`).
const DUTY_WINDOW_MS: u32 = 3_600_000;
/// LBT starvation window in ms (`getTxStarvationDuration`).
const TX_STARVATION_MS: u32 = 60_000;

impl<H: MeshHandler + ZcConfigSource> MeshHandler for ZcPolicy<H> {
    // ---- wrapper owns: dispatcher policy ----
    fn rx_delay_ms(&self, _score: f32, _airtime_ms: u32) -> u32 {
        0
    }
    fn cad_fail_retry_delay_ms(&self, rng: &mut dyn Rng) -> u32 {
        // Mesh::getCADFailRetryDelay
        rng.next_int(1, 4) * 120
    }
    fn cad_fail_max_duration_ms(&self) -> u32 {
        4_000
    }
    fn interference_threshold(&self) -> i16 {
        self.inner.zc_config().interference_threshold
    }
    fn duty_cycle(&self) -> DutyCycle {
        DutyCycle::Percent {
            pct: self.inner.zc_config().duty_pct,
            admin_exempt: true,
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

    // ---- wrapper owns: delays ----
    fn retransmit_delay_ms(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> u32 {
        // Mesh::computeAdaptiveFloodDelay
        let factor = self.contention.flood_delay_factor();
        let airtime = ctx.airtime_ms(p.path_byte_len() + usize::from(p.payload_len) + 2);
        let max = flood_jitter_max_ms(airtime, factor);
        20 + ctx.rng().next_int(0, max + 1)
    }
    fn direct_retransmit_delay_ms(&mut self, ctx: &mut MeshCtx<'_>, p: &Packet) -> u32 {
        // Mesh::computeAdaptiveDirectDelay
        let airtime = ctx.airtime_ms(p.path_byte_len() + usize::from(p.payload_len) + 2);
        let factor_milli = ctx.rng().next_int(250, 401);
        let max = airtime * factor_milli / 1000;
        20 + ctx.rng().next_int(0, max + 1)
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
        if self.contention.record_dupe_if_tracked(h, ctx.millis()) {
            self.extend_pending_retransmit(ctx, h);
        }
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
        let own = (t != MAINTENANCE_IDLE).then_some(t);
        match (own, self.inner.ms_until_maintenance(now)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    fn on_maintenance(&mut self, ctx: &mut MeshCtx<'_>) {
        self.contention.tick(ctx.millis());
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
        self.inner.log_rx(p, len, score);
    }
    fn log_tx(&mut self, p: &Packet, len: usize) {
        self.inner.log_tx(p, len);
    }
    fn log_tx_fail(&mut self, p: &Packet, len: usize) {
        self.inner.log_tx_fail(p, len);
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
                admin_exempt: true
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
            let d = zc.cad_fail_retry_delay_ms(&mut rng);
            assert!(d == 120 || d == 240 || d == 360, "{d}");
        }
        // Prefs changes apply at once.
        zc.inner_mut().cfg = Some(ZcPolicyConfig {
            duty_pct: 50,
            interference_threshold: -90,
            initial_flood_jitter: None,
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
    fn jitter_is_zero_without_config_and_adaptive_delays_start_at_20() {
        let mut zc = ZcPolicy::new(Probe::default());
        let mut rig = Rig::new();
        let mut mesh =
            Mesh::<QueueRadio<4>>::new(QueueRadio::new(), LocalIdentity::from_seed(&[1; 32]), 0);
        let mut sys = rig.sys();
        let p = flood_packet(1);
        mesh.with_ctx(&mut zc, &mut sys.env, |zc, ctx| {
            assert_eq!(zc.initial_flood_jitter_ms(ctx, &p), 0);
            for _ in 0..50 {
                let f = zc.retransmit_delay_ms(ctx, &p);
                let d = zc.direct_retransmit_delay_ms(ctx, &p);
                assert!((20..=20 + 300).contains(&f), "{f}");
                // 50 ms airtime x at most 0.40.
                assert!((20..=20 + 20).contains(&d), "{d}");
            }
        });
    }
}
