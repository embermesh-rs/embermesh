//! Auto-resend of a flood packet that was not heard being repeated (FluxCore `flood.retry`).
//!
//! Pure bookkeeping. The caller feeds it TX completions and parsed RX packets, arms deadlines,
//! and queues the packets that [`FloodRetry::take_due`] returns. Times are wrapping `u32`
//! milliseconds.

use meshcore::consts::{PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_MULTIPART, PAYLOAD_TYPE_TRACE};
use meshcore::packet::Packet;

use super::maintenance_until;

/// Packets tracked at once.
pub const RETRY_SLOTS: usize = 4;
/// Most resends of one packet.
pub const RETRY_MAX: u8 = 3;
/// Shortest configured wait.
pub const RETRY_WAIT_MIN_MS: u16 = 500;
/// Longest wait, configured or automatic.
pub const RETRY_WAIT_MAX_MS: u16 = 30_000;
/// Resends are dropped instead of queued when this many packets are already waiting to send.
const QUEUE_LIMIT: usize = 2;
/// How long a handed-out resend may stay unreported (neither sent nor failed) before the
/// caller is asked whether it is still queued; while it is, the check repeats this often.
pub const RESEND_STALE_MS: u32 = 60_000;
/// How long a closed slot keeps absorbing a late TX report of its packet, so a resend that
/// still goes out is not tracked again as a new packet.
const LINGER_MS: u32 = RETRY_WAIT_MAX_MS as u32;

/// Automatic wait (a configured 0): `1000 + 8 * airtime`, capped at [`RETRY_WAIT_MAX_MS`].
pub fn auto_wait_ms(airtime_ms: u32) -> u32 {
    airtime_ms
        .saturating_mul(8)
        .saturating_add(1000)
        .min(u32::from(RETRY_WAIT_MAX_MS))
}

/// Whether `p` may be tracked: not an advert, trace or multipart, not marked
/// do-not-retransmit (`0xFF`), and not a direct packet with an empty path.
pub fn retry_eligible(p: &Packet) -> bool {
    if p.is_marked_do_not_retransmit() {
        return false;
    }
    if matches!(
        p.payload_type(),
        PAYLOAD_TYPE_ADVERT | PAYLOAD_TYPE_TRACE | PAYLOAD_TYPE_MULTIPART
    ) {
        return false;
    }
    !(p.is_route_direct() && p.path_hash_count() == 0)
}

/// Counters for `get flood.retry.stats`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FloodRetryStats {
    /// Packets that entered a slot.
    pub tracked: u32,
    /// Echo heard before any resend.
    pub echoed: u32,
    /// Resends handed out.
    pub resent: u32,
    /// Echo heard after a resend.
    pub rescued: u32,
    /// Resends not sent: queue busy or TX failed.
    pub skipped: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    /// Unused slot. The zero discriminant, so an empty tracker is all zero bytes.
    #[default]
    Free,
    /// Waiting for an echo, with resends left.
    Watch,
    /// A resend was handed out and is queued or on air.
    Resending,
    /// The last resend went out; waiting for an echo, then done.
    Final,
    /// Echo heard while the resend was queued; the queued copy must be withdrawn.
    Cancel,
    /// Closed, but a resend may still be reported sent: absorbs that report (no new slot,
    /// no counter) until its deadline.
    Linger,
}

#[derive(Clone, Debug, Default)]
struct Slot {
    pkt: Packet,
    phase: Phase,
    armed: bool,
    deadline: u32,
    left: u8,
    resent: bool,
}

/// The retry tracker. See the module docs. Every byte of [`FloodRetry::new`] is zero, so a
/// role holding one can sit in `.bss`.
#[derive(Clone, Debug)]
pub struct FloodRetry {
    slots: [Slot; RETRY_SLOTS],
    stats: FloodRetryStats,
}

impl Default for FloodRetry {
    fn default() -> Self {
        Self::new()
    }
}

/// Same packet as sent: header, hop count and payload (SNR and stale bytes ignored).
fn same_sent(a: &Packet, b: &Packet) -> bool {
    a.header == b.header && a.path_len == b.path_len && same_payload(a, b)
}

fn same_payload(a: &Packet, b: &Packet) -> bool {
    let n = usize::from(a.payload_len).min(a.payload.len());
    a.payload_type() == b.payload_type()
        && a.payload_len == b.payload_len
        && a.payload[..n] == b.payload[..n]
}

/// `rx` is a repeat of `sent`: same payload, one more hop (flood) or one fewer (direct).
fn is_echo(sent: &Packet, rx: &Packet) -> bool {
    if !same_payload(sent, rx) {
        return false;
    }
    let (s, r) = (sent.path_hash_count(), rx.path_hash_count());
    (sent.is_route_flood() && rx.is_route_flood() && r > s)
        || (sent.is_route_direct() && rx.is_route_direct() && r < s)
}

impl FloodRetry {
    /// An empty tracker.
    pub const fn new() -> Self {
        Self {
            slots: [const {
                Slot {
                    pkt: Packet::new(),
                    phase: Phase::Free,
                    armed: false,
                    deadline: 0,
                    left: 0,
                    resent: false,
                }
            }; RETRY_SLOTS],
            stats: FloodRetryStats {
                tracked: 0,
                echoed: 0,
                resent: 0,
                rescued: 0,
                skipped: 0,
            },
        }
    }

    /// The slots in use.
    fn used(&mut self) -> impl Iterator<Item = &mut Slot> {
        self.slots.iter_mut().filter(|s| s.phase != Phase::Free)
    }

    /// TX completed. `count` 0 clears every slot. If `p` matches a slot that is resending,
    /// re-arm it (resends left > 0) or move it to a final watch. Otherwise track `p` if it is
    /// eligible and a slot is free (when full, `p` is not tracked).
    pub fn on_tx(&mut self, p: &Packet, count: u8) {
        if count == 0 {
            for s in &mut self.slots {
                s.phase = Phase::Free;
            }
            return;
        }
        if let Some(s) = self.used().find(|s| same_sent(&s.pkt, p)) {
            match s.phase {
                Phase::Resending => {
                    s.phase = if s.left > 0 {
                        Phase::Watch
                    } else {
                        Phase::Final
                    };
                    s.armed = false;
                }
                // The late report a lingering slot was kept for.
                Phase::Linger => s.phase = Phase::Free,
                _ => {}
            }
            return;
        }
        if !retry_eligible(p) {
            return;
        }
        if let Some(free) = self.slots.iter_mut().find(|s| s.phase == Phase::Free) {
            free.pkt.clone_from(p);
            free.phase = Phase::Watch;
            free.armed = false;
            free.deadline = 0;
            free.left = count.min(RETRY_MAX);
            free.resent = false;
            self.stats.tracked = self.stats.tracked.wrapping_add(1);
        }
    }

    /// TX failed: drop a matching resending slot (`skipped` += 1).
    pub fn on_tx_fail(&mut self, p: &Packet) {
        for s in &mut self.slots {
            if same_sent(&s.pkt, p) {
                match s.phase {
                    Phase::Resending => {
                        s.phase = Phase::Free;
                        self.stats.skipped = self.stats.skipped.wrapping_add(1);
                    }
                    Phase::Linger => s.phase = Phase::Free,
                    _ => {}
                }
            }
        }
    }

    /// Any parsed RX. Echo = same payload type, length and bytes, and either
    /// (both flood and rx hops > sent hops) or (both direct and rx hops < sent hops).
    /// A matching slot is closed (echoed, or rescued after a resend). If its resend is
    /// queued, it is marked cancel-pending.
    pub fn on_rx(&mut self, p: &Packet) {
        for s in &mut self.slots {
            if matches!(s.phase, Phase::Free | Phase::Cancel | Phase::Linger) || !is_echo(&s.pkt, p)
            {
                continue;
            }
            if s.resent {
                self.stats.rescued = self.stats.rescued.wrapping_add(1);
            } else {
                self.stats.echoed = self.stats.echoed.wrapping_add(1);
            }
            s.phase = if s.phase == Phase::Resending {
                Phase::Cancel
            } else {
                Phase::Free
            };
        }
    }

    /// `Some(0)` while a slot is unarmed or cancel-pending; `None` when idle.
    pub fn ms_until_due(&self, now: u32) -> Option<u32> {
        let mut out: Option<u32> = None;
        for s in &self.slots {
            let t = match s.phase {
                Phase::Cancel => 0,
                Phase::Free => continue,
                Phase::Resending | Phase::Linger => maintenance_until(now, s.deadline),
                Phase::Watch | Phase::Final if !s.armed => 0,
                Phase::Watch | Phase::Final => maintenance_until(now, s.deadline),
            };
            out = Some(out.map_or(t, |o| o.min(t)));
        }
        out
    }

    /// Gives unarmed slots deadline `now` + `wait_cfg_ms` (clamped to the wait limits), or
    /// `now` + [`auto_wait_ms`]`(airtime(raw_len))` if it is 0.
    pub fn arm(&mut self, now: u32, wait_cfg_ms: u16, airtime: &dyn Fn(usize) -> u32) {
        for s in &mut self.slots {
            if s.armed || !matches!(s.phase, Phase::Watch | Phase::Final) {
                continue;
            }
            let wait = if wait_cfg_ms == 0 {
                auto_wait_ms(airtime(s.pkt.raw_len()))
            } else {
                u32::from(wait_cfg_ms.clamp(RETRY_WAIT_MIN_MS, RETRY_WAIT_MAX_MS))
            };
            s.deadline = now.wrapping_add(wait);
            s.armed = true;
        }
    }

    /// Calls `f` with each packet whose queued resend must be withdrawn; `f` returns whether
    /// it found and removed it. Found: the slot is freed. Not found (the resend is on air): the
    /// slot lingers until `now` + 30 s so the coming TX report does not start a new slot.
    pub fn take_cancels(&mut self, now: u32, f: &mut dyn FnMut(&Packet) -> bool) {
        for s in &mut self.slots {
            if s.phase == Phase::Cancel {
                if f(&s.pkt) {
                    s.phase = Phase::Free;
                } else {
                    s.phase = Phase::Linger;
                    s.deadline = now.wrapping_add(LINGER_MS);
                }
            }
        }
    }

    /// Forgets the packets `pick` takes: they are not sent again. `withdraw` removes a queued
    /// resend and returns whether it found it. One that is neither queued nor reported can be on
    /// the air, if `sending`: its slot stays, so that the caller finds it again when it comes back
    /// to the queue or was sent.
    pub fn forget(
        &mut self,
        sending: bool,
        pick: &dyn Fn(&Packet) -> bool,
        withdraw: &mut dyn FnMut(&Packet) -> bool,
    ) {
        for s in &mut self.slots {
            let handed_out = matches!(s.phase, Phase::Resending | Phase::Cancel | Phase::Linger);
            if s.phase != Phase::Free
                && pick(&s.pkt)
                && (!handed_out || withdraw(&s.pkt) || !sending)
            {
                s.phase = Phase::Free;
            }
        }
    }

    /// Checks handed-out resends that have gone unreported for [`RESEND_STALE_MS`]. If
    /// `queued` says the packet is still in the outbound queue, the check is pushed back;
    /// otherwise the resend was lost (dropped or freed elsewhere): `skipped` += 1 and the slot
    /// lingers, so a late TX report of it is absorbed. Also frees lingering slots past their
    /// deadline.
    pub fn take_stale(&mut self, now: u32, queued: &mut dyn FnMut(&Packet) -> bool) {
        for s in &mut self.slots {
            if !matches!(s.phase, Phase::Resending | Phase::Linger)
                || maintenance_until(now, s.deadline) != 0
            {
                continue;
            }
            if s.phase == Phase::Linger {
                s.phase = Phase::Free;
            } else if queued(&s.pkt) {
                s.deadline = now.wrapping_add(RESEND_STALE_MS);
            } else {
                s.phase = Phase::Linger;
                s.deadline = now.wrapping_add(LINGER_MS);
                self.stats.skipped = self.stats.skipped.wrapping_add(1);
            }
        }
    }

    /// The next due slot. If `queued >= 2`, it is dropped (`skipped` += 1) and the next is
    /// tried. Otherwise its resends-left is decremented and a copy is returned to queue.
    /// A final watch that expires is freed silently.
    pub fn take_due(&mut self, now: u32, queued: usize) -> Option<Packet> {
        for s in &mut self.slots {
            if !s.armed
                || !matches!(s.phase, Phase::Watch | Phase::Final)
                || maintenance_until(now, s.deadline) != 0
            {
                continue;
            }
            if s.phase == Phase::Final {
                s.phase = Phase::Free;
            } else if queued >= QUEUE_LIMIT {
                s.phase = Phase::Free;
                self.stats.skipped = self.stats.skipped.wrapping_add(1);
            } else {
                s.left = s.left.saturating_sub(1);
                s.phase = Phase::Resending;
                s.deadline = now.wrapping_add(RESEND_STALE_MS);
                s.resent = true;
                self.stats.resent = self.stats.resent.wrapping_add(1);
                return Some(s.pkt.clone());
            }
        }
        None
    }

    /// The counters.
    pub fn stats(&self) -> FloodRetryStats {
        self.stats
    }

    /// Zeroes the counters.
    pub fn reset_stats(&mut self) {
        self.stats = FloodRetryStats::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshcore::consts::{PAYLOAD_TYPE_GRP_TXT, ROUTE_TYPE_DIRECT, ROUTE_TYPE_FLOOD};

    fn pkt(route: u8, ty: u8, hops: u8, tag: u8) -> Packet {
        let mut p = Packet::new();
        p.header = route | (ty << 2);
        p.path_len = hops;
        p.payload_len = 3;
        p.payload[..3].copy_from_slice(&[tag, 2, 3]);
        p
    }

    fn flood(hops: u8, tag: u8) -> Packet {
        pkt(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_GRP_TXT, hops, tag)
    }

    fn air(_: usize) -> u32 {
        100
    }

    #[test]
    fn auto_wait_formula_and_cap() {
        assert_eq!(auto_wait_ms(0), 1000);
        assert_eq!(auto_wait_ms(100), 1800);
        assert_eq!(auto_wait_ms(u32::MAX), 30_000);
        assert_eq!(auto_wait_ms(10_000), 30_000);
    }

    #[test]
    fn eligibility() {
        assert!(retry_eligible(&flood(0, 1)));
        for t in [
            PAYLOAD_TYPE_ADVERT,
            PAYLOAD_TYPE_TRACE,
            PAYLOAD_TYPE_MULTIPART,
        ] {
            assert!(!retry_eligible(&pkt(ROUTE_TYPE_FLOOD, t, 0, 1)));
        }
        let mut p = flood(0, 1);
        p.mark_do_not_retransmit();
        assert!(!retry_eligible(&p));
        assert!(!retry_eligible(&pkt(
            ROUTE_TYPE_DIRECT,
            PAYLOAD_TYPE_GRP_TXT,
            0,
            1
        )));
        assert!(retry_eligible(&pkt(
            ROUTE_TYPE_DIRECT,
            PAYLOAD_TYPE_GRP_TXT,
            2,
            1
        )));
    }

    #[test]
    fn ineligible_not_tracked() {
        let mut r = FloodRetry::new();
        r.on_tx(&pkt(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_ADVERT, 0, 1), 1);
        assert_eq!(r.ms_until_due(0), None);
        assert_eq!(r.stats().tracked, 0);
    }

    #[test]
    fn flood_echo_closes_slot() {
        let mut r = FloodRetry::new();
        r.on_tx(&flood(0, 1), 1);
        assert_eq!(r.stats().tracked, 1);
        r.on_rx(&flood(0, 1)); // same hops: not an echo
        r.on_rx(&flood(1, 2)); // other payload
        assert_eq!(r.ms_until_due(0), Some(0));
        r.on_rx(&flood(1, 1));
        assert_eq!(r.stats().echoed, 1);
        assert_eq!(r.ms_until_due(0), None);
        r.arm(0, 0, &air);
        assert_eq!(r.take_due(u32::MAX / 2, 0), None);
    }

    #[test]
    fn direct_echo_needs_fewer_hops() {
        let mut r = FloodRetry::new();
        let d = |h, t| pkt(ROUTE_TYPE_DIRECT, PAYLOAD_TYPE_GRP_TXT, h, t);
        r.on_tx(&d(2, 1), 1);
        r.on_rx(&d(2, 1));
        r.on_rx(&d(3, 1));
        r.on_rx(&flood(1, 1)); // wrong route kind
        assert_eq!(r.stats().echoed, 0);
        r.on_rx(&d(1, 1));
        assert_eq!(r.stats().echoed, 1);
        assert_eq!(r.ms_until_due(0), None);
    }

    #[test]
    fn arm_and_deadlines() {
        let mut r = FloodRetry::new();
        r.on_tx(&flood(0, 1), 1);
        assert_eq!(r.ms_until_due(5), Some(0));
        r.arm(1000, 0, &air); // auto: 1000 + 800
        assert_eq!(r.ms_until_due(1000), Some(1800));
        assert_eq!(r.ms_until_due(2000), Some(800));
        assert_eq!(r.take_due(2799, 0), None);
        assert!(r.take_due(2800, 0).is_some());
        // Re-arming does not move an armed slot, and clamps configured waits.
        let mut r = FloodRetry::new();
        r.on_tx(&flood(0, 1), 1);
        r.arm(0, 10, &air);
        assert_eq!(r.ms_until_due(0), Some(u32::from(RETRY_WAIT_MIN_MS)));
        r.arm(0, 20_000, &air);
        assert_eq!(r.ms_until_due(0), Some(u32::from(RETRY_WAIT_MIN_MS)));
        let mut r = FloodRetry::new();
        r.on_tx(&flood(0, 1), 1);
        r.arm(0, u16::MAX, &air);
        assert_eq!(r.ms_until_due(0), Some(u32::from(RETRY_WAIT_MAX_MS)));
    }

    #[test]
    fn deadline_wraps() {
        let mut r = FloodRetry::new();
        r.on_tx(&flood(0, 1), 1);
        r.arm(u32::MAX - 100, 1000, &air);
        assert_eq!(r.ms_until_due(u32::MAX - 100), Some(1000));
        assert!(r.take_due(899, 0).is_some());
    }

    #[test]
    fn queue_busy_skips() {
        let mut r = FloodRetry::new();
        r.on_tx(&flood(0, 1), 1);
        r.on_tx(&flood(0, 2), 1);
        r.arm(0, 500, &air);
        // First is skipped (queued 2), the next is also skipped: both dropped.
        assert_eq!(r.take_due(500, 2), None);
        assert_eq!(r.stats().skipped, 2);
        assert_eq!(r.stats().resent, 0);
        assert_eq!(r.ms_until_due(500), None);
        // One queued is fine.
        r.on_tx(&flood(0, 3), 1);
        r.arm(0, 500, &air);
        assert_eq!(r.take_due(500, 1), Some(flood(0, 3)));
    }

    #[test]
    fn three_resends_then_final_watch() {
        let mut r = FloodRetry::new();
        let p = flood(0, 1);
        r.on_tx(&p, 3);
        let mut now = 0;
        for n in 1..=3u32 {
            r.arm(now, 500, &air);
            now += 500;
            assert_eq!(r.take_due(now, 0), Some(p.clone()));
            assert_eq!(r.stats().resent, n);
            assert_eq!(r.ms_until_due(now), Some(RESEND_STALE_MS)); // resending: stale check
            assert_eq!(r.take_due(now, 0), None);
            r.on_tx(&p, 3);
        }
        // Final watch: armed, no more resends, expires silently.
        assert_eq!(r.ms_until_due(now), Some(0)); // unarmed
        r.arm(now, 500, &air);
        assert_eq!(r.take_due(now + 500, 0), None);
        assert_eq!(r.ms_until_due(now + 500), None);
        let s = r.stats();
        assert_eq!(
            (s.tracked, s.resent, s.skipped, s.echoed, s.rescued),
            (1, 3, 0, 0, 0)
        );
    }

    #[test]
    fn count_is_capped_at_max() {
        let mut r = FloodRetry::new();
        let p = flood(0, 1);
        r.on_tx(&p, 200);
        let mut n = 0;
        let mut now = 0;
        loop {
            r.arm(now, 500, &air);
            now += 500;
            if r.take_due(now, 0).is_none() {
                break;
            }
            n += 1;
            r.on_tx(&p, 200);
        }
        assert_eq!(n, RETRY_MAX);
    }

    #[test]
    fn rescued_after_resend_in_final_watch() {
        let mut r = FloodRetry::new();
        let p = flood(0, 1);
        r.on_tx(&p, 1);
        r.arm(0, 500, &air);
        assert!(r.take_due(500, 0).is_some());
        r.on_tx(&p, 1);
        r.on_rx(&flood(2, 1));
        assert_eq!(r.stats().rescued, 1);
        assert_eq!(r.stats().echoed, 0);
        assert_eq!(r.ms_until_due(500), None);
        let mut n = 0;
        r.take_cancels(500, &mut |_| {
            n += 1;
            true
        });
        assert_eq!(n, 0);
    }

    #[test]
    fn echo_while_resend_queued_cancels() {
        let mut r = FloodRetry::new();
        let p = flood(0, 1);
        r.on_tx(&p, 2);
        r.arm(0, 500, &air);
        assert!(r.take_due(500, 0).is_some());
        r.on_rx(&flood(1, 1));
        assert_eq!(r.stats().rescued, 1);
        assert_eq!(r.ms_until_due(500), Some(0));
        let mut got = None;
        r.take_cancels(500, &mut |q| {
            assert!(got.is_none());
            got = Some(q.clone());
            true
        });
        assert_eq!(got, Some(p.clone()));
        assert_eq!(r.ms_until_due(500), None);
        r.take_cancels(500, &mut |_| panic!("flags cleared"));
    }

    #[test]
    fn tx_fail_drops_resending_slot() {
        let mut r = FloodRetry::new();
        let p = flood(0, 1);
        r.on_tx(&p, 2);
        r.on_tx_fail(&p); // still watching: untouched
        assert_eq!(r.stats().skipped, 0);
        r.arm(0, 500, &air);
        assert!(r.take_due(500, 0).is_some());
        r.on_tx_fail(&p);
        assert_eq!(r.stats().skipped, 1);
        assert_eq!(r.ms_until_due(500), None);
    }

    #[test]
    fn full_tracker_ignores_new_packets() {
        let mut r = FloodRetry::new();
        for t in 0..RETRY_SLOTS as u8 {
            r.on_tx(&flood(0, t), 1);
        }
        assert_eq!(r.stats().tracked, RETRY_SLOTS as u32);
        r.on_tx(&flood(0, 99), 1);
        assert_eq!(r.stats().tracked, RETRY_SLOTS as u32);
        // Re-sending a tracked packet does not take a slot either.
        r.on_tx(&flood(0, 0), 1);
        assert_eq!(r.stats().tracked, RETRY_SLOTS as u32);
        r.on_rx(&flood(1, 2));
        r.on_tx(&flood(0, 99), 1);
        assert_eq!(r.stats().tracked, RETRY_SLOTS as u32 + 1);
    }

    #[test]
    fn count_zero_clears_every_slot() {
        let mut r = FloodRetry::new();
        r.on_tx(&flood(0, 1), 1);
        r.on_tx(&flood(0, 2), 1);
        r.arm(0, 500, &air);
        r.on_tx(&flood(0, 3), 0);
        assert_eq!(r.ms_until_due(0), None);
        assert_eq!(r.take_due(10_000, 0), None);
        assert_eq!(r.stats().tracked, 2);
    }

    #[test]
    fn stats_reset() {
        let mut r = FloodRetry::new();
        r.on_tx(&flood(0, 1), 1);
        r.reset_stats();
        assert_eq!(r.stats(), FloodRetryStats::default());
    }

    #[test]
    fn ram_stays_small() {
        // One Packet clone per slot plus a few bytes of state.
        assert!(core::mem::size_of::<FloodRetry>() <= 1100);
    }

    #[test]
    fn cancel_with_the_resend_on_air_absorbs_its_tx_report() {
        let mut r = FloodRetry::new();
        let p = flood(0, 1);
        r.on_tx(&p, 3);
        r.arm(0, 500, &air);
        assert!(r.take_due(500, 0).is_some());
        r.on_rx(&flood(1, 1));
        // Not in the queue any more: it is being transmitted.
        r.take_cancels(600, &mut |_| false);
        assert_eq!(r.ms_until_due(600), Some(LINGER_MS));
        r.on_rx(&flood(2, 1));
        assert_eq!(r.stats().rescued, 1, "a lingering slot counts no echo");
        r.on_tx(&p, 3);
        let s = r.stats();
        assert_eq!(
            (s.tracked, s.resent, s.rescued),
            (1, 1, 1),
            "not tracked again"
        );
        assert_eq!(r.ms_until_due(700), None);
    }

    #[test]
    fn lingering_slot_expires() {
        let mut r = FloodRetry::new();
        let p = flood(0, 1);
        r.on_tx(&p, 1);
        r.arm(0, 500, &air);
        assert!(r.take_due(500, 0).is_some());
        r.on_rx(&flood(1, 1));
        r.take_cancels(500, &mut |_| false);
        r.take_stale(500 + LINGER_MS - 1, &mut |_| unreachable!());
        assert!(r.ms_until_due(500 + LINGER_MS - 1).is_some());
        r.take_stale(500 + LINGER_MS, &mut |_| unreachable!());
        assert_eq!(r.ms_until_due(500 + LINGER_MS), None);
        // A failed report of a lingering slot frees it without a count.
        r.on_tx(&p, 1);
        r.arm(0, 500, &air);
        assert!(r.take_due(1000, 0).is_some());
        r.on_rx(&flood(1, 1));
        r.take_cancels(1000, &mut |_| false);
        r.on_tx_fail(&p);
        assert_eq!(r.stats().skipped, 0);
        assert_eq!(r.ms_until_due(1000), None);
    }

    #[test]
    fn unreported_resend_is_checked_and_reaped_when_no_longer_queued() {
        let mut r = FloodRetry::new();
        let p = flood(0, 1);
        r.on_tx(&p, 2);
        r.arm(0, 500, &air);
        assert!(r.take_due(500, 0).is_some());
        let due = 500 + RESEND_STALE_MS;
        assert_eq!(r.ms_until_due(500), Some(RESEND_STALE_MS));
        // Still queued (duty cycle hold): pushed back.
        let mut asked = 0;
        r.take_stale(due, &mut |q| {
            asked += 1;
            assert_eq!(q, &p);
            true
        });
        assert_eq!(asked, 1);
        assert_eq!(r.stats().skipped, 0);
        assert_eq!(r.ms_until_due(due), Some(RESEND_STALE_MS));
        // Gone without a report: skipped, and a late report is absorbed.
        r.take_stale(due + RESEND_STALE_MS, &mut |_| false);
        assert_eq!(r.stats().skipped, 1);
        r.on_tx(&p, 2);
        assert_eq!(r.stats().tracked, 1);
        assert_eq!(r.ms_until_due(due + RESEND_STALE_MS), None);
    }
}
