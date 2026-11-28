//! RX-busy gate: "is a frame arriving right now?" (ZephCore ADR 0006, layers 1-2).
//!
//! Pure state machine, driven by the radio service with the IRQs it takes
//! from the chip and a millisecond clock:
//!
//! 1. A HEADER_VALID event latches "receiving" until a terminal event
//!    (RX_DONE / CRC_ERR / TIMEOUT), an RX (re)start or TX entry, bounded by
//!    [`max_payload_ms`] because continuous RX has no timer of its own.
//! 2. When not latched, the chip's non-destructive IRQ status is evaluated:
//!    a raw HEADER_VALID (DIO1 not yet serviced) is busy under the same bound;
//!    a PREAMBLE_DETECTED is busy for an SF-aware grace
//!    ([`preamble_grace_ms`]), after which it is taken to be a foreign sync
//!    word and the caller is told to clear it.
//!
//! The gate never touches the chip; [`GateVerdict::clear`] names the bits the
//! caller must clear.

use crate::timing::{max_payload_ms, preamble_grace_ms};
use crate::types::{Irq, ModemConfig};

/// Outcome of one [`RxBusyGate::evaluate`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GateVerdict {
    /// A frame is (or may be) arriving: do not transmit.
    pub busy: bool,
    /// IRQ bits the caller must clear on the chip (empty for none).
    pub clear: Irq,
}

/// RX-busy latch and preamble grace. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RxBusyGate {
    grace_ms: u32,
    payload_ms: u32,
    header_seen_at: Option<u32>,
    raw_header_seen_at: Option<u32>,
    preamble_seen_at: Option<u32>,
}

impl Default for RxBusyGate {
    fn default() -> Self {
        Self::new()
    }
}

impl RxBusyGate {
    /// A gate with the "unconfigured" bounds (1 s grace, 30 s payload).
    pub const fn new() -> Self {
        Self {
            grace_ms: 1000,
            payload_ms: 30_000,
            header_seen_at: None,
            raw_header_seen_at: None,
            preamble_seen_at: None,
        }
    }

    /// Recompute the bounds for a new modem configuration.
    pub fn set_modem(&mut self, cfg: &ModemConfig) {
        self.grace_ms = preamble_grace_ms(cfg.sf, cfg.bw_hz, cfg.preamble_len);
        self.payload_ms = max_payload_ms(cfg.sf, cfg.bw_hz);
    }

    /// Current preamble grace in ms.
    pub fn grace_ms(&self) -> u32 {
        self.grace_ms
    }

    /// Current payload-phase bound in ms.
    pub fn payload_ms(&self) -> u32 {
        self.payload_ms
    }

    /// Forget everything: call on every RX (re)start, terminal event and TX
    /// entry.
    pub fn reset(&mut self) {
        self.header_seen_at = None;
        self.raw_header_seen_at = None;
        self.preamble_seen_at = None;
    }

    /// Whether the HEADER_VALID latch is set (regardless of its deadline).
    pub fn is_latched(&self) -> bool {
        self.header_seen_at.is_some()
    }

    /// Feed an IRQ set taken from the chip (DIO1 event).
    ///
    /// Terminal events win over a co-firing HEADER_VALID.
    pub fn on_irq(&mut self, irq: Irq, now_ms: u32) {
        if irq.intersects(Irq::RX_TERMINAL) {
            self.reset();
        } else if irq.contains(Irq::HEADER_VALID) {
            self.header_seen_at = Some(now_ms);
            self.preamble_seen_at = None;
        }
    }

    /// Busy from the latch alone, without reading the chip. `None` means the
    /// latch is not set or has expired, and [`evaluate`](Self::evaluate)
    /// must be called with a fresh IRQ status.
    pub fn latched_busy(&self, now_ms: u32) -> Option<bool> {
        let seen = self.header_seen_at?;
        (now_ms.wrapping_sub(seen) < self.payload_ms).then_some(true)
    }

    /// Decide whether a frame is arriving, from the chip's current
    /// (non-destructive) IRQ status.
    pub fn evaluate(&mut self, status: Irq, now_ms: u32) -> GateVerdict {
        const BUSY: GateVerdict = GateVerdict {
            busy: true,
            clear: Irq::empty(),
        };

        if let Some(seen) = self.header_seen_at {
            if now_ms.wrapping_sub(seen) < self.payload_ms {
                return BUSY;
            }
            self.reset();
            return GateVerdict {
                busy: false,
                clear: Irq::RX_PROGRESS,
            };
        }

        if status.contains(Irq::HEADER_VALID) {
            let seen = *self.raw_header_seen_at.get_or_insert(now_ms);
            if now_ms.wrapping_sub(seen) < self.payload_ms {
                return BUSY;
            }
            self.reset();
            return GateVerdict {
                busy: false,
                clear: Irq::RX_PROGRESS,
            };
        }

        if status.contains(Irq::PREAMBLE_DETECTED) {
            let seen = *self.preamble_seen_at.get_or_insert(now_ms);
            if now_ms.wrapping_sub(seen) < self.grace_ms {
                return BUSY;
            }
            self.preamble_seen_at = None;
            return GateVerdict {
                busy: false,
                clear: Irq::PREAMBLE_DETECTED,
            };
        }

        self.preamble_seen_at = None;
        self.raw_header_seen_at = None;
        GateVerdict::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timing::preamble_len_for_sf;

    fn gate() -> RxBusyGate {
        let mut g = RxBusyGate::new();
        g.set_modem(&ModemConfig {
            freq_hz: 869_618_000,
            bw_hz: 62_500,
            sf: 8,
            cr: 5,
            tx_power_dbm: 22,
            sync_word: 0x12,
            preamble_len: preamble_len_for_sf(8),
        });
        g
    }

    #[test]
    fn bounds_follow_modem() {
        let g = gate();
        assert_eq!(g.grace_ms(), 164);
        assert_eq!(g.payload_ms(), 3663);
        let d = RxBusyGate::default();
        assert_eq!((d.grace_ms(), d.payload_ms()), (1000, 30_000));
    }

    #[test]
    fn idle_channel_is_free() {
        let mut g = gate();
        assert_eq!(g.evaluate(Irq::empty(), 5), GateVerdict::default());
        assert_eq!(g.latched_busy(5), None);
    }

    #[test]
    fn header_latch_until_terminal() {
        let mut g = gate();
        g.on_irq(Irq::HEADER_VALID, 100);
        assert!(g.is_latched());
        assert_eq!(g.latched_busy(200), Some(true));
        // Status no longer shows anything (bits were cleared on take): still busy.
        assert!(g.evaluate(Irq::empty(), 200).busy);
        g.on_irq(Irq::RX_DONE, 300);
        assert!(!g.is_latched());
        assert!(!g.evaluate(Irq::empty(), 301).busy);
    }

    #[test]
    fn each_terminal_event_releases() {
        for t in [
            Irq::RX_DONE,
            Irq::CRC_ERR,
            Irq::TIMEOUT,
            Irq::RX_DONE | Irq::CRC_ERR,
        ] {
            let mut g = gate();
            g.on_irq(Irq::HEADER_VALID, 0);
            g.on_irq(t, 10);
            assert!(!g.is_latched(), "{t:?}");
        }
    }

    #[test]
    fn terminal_wins_on_cofire() {
        let mut g = gate();
        g.on_irq(Irq::HEADER_VALID | Irq::RX_DONE, 10);
        assert!(!g.is_latched());
    }

    #[test]
    fn latch_deadline_releases_and_clears() {
        let mut g = gate();
        g.on_irq(Irq::HEADER_VALID, 1000);
        assert!(g.evaluate(Irq::empty(), 1000 + 3662).busy);
        assert_eq!(g.latched_busy(1000 + 3663), None);
        let v = g.evaluate(Irq::empty(), 1000 + 3663);
        assert_eq!(
            v,
            GateVerdict {
                busy: false,
                clear: Irq::RX_PROGRESS
            }
        );
        assert!(!g.is_latched());
    }

    #[test]
    fn raw_header_bounded_when_dio1_missing() {
        let mut g = gate();
        assert!(g.evaluate(Irq::HEADER_VALID, 0).busy);
        assert!(g.evaluate(Irq::HEADER_VALID, 3662).busy);
        let v = g.evaluate(Irq::HEADER_VALID, 3663);
        assert!(!v.busy);
        assert_eq!(v.clear, Irq::RX_PROGRESS);
        // Bits cleared by the caller: a fresh header starts a new bound.
        assert!(g.evaluate(Irq::HEADER_VALID, 4000).busy);
    }

    #[test]
    fn preamble_grace_then_release() {
        let mut g = gate();
        assert!(g.evaluate(Irq::PREAMBLE_DETECTED, 50).busy);
        assert!(g.evaluate(Irq::PREAMBLE_DETECTED, 50 + 163).busy);
        let v = g.evaluate(Irq::PREAMBLE_DETECTED, 50 + 164);
        assert_eq!(
            v,
            GateVerdict {
                busy: false,
                clear: Irq::PREAMBLE_DETECTED
            }
        );
        // After the caller clears the bit, a new preamble gets a new grace.
        assert!(g.evaluate(Irq::PREAMBLE_DETECTED, 400).busy);
    }

    #[test]
    fn header_promotes_preamble() {
        let mut g = gate();
        assert!(g.evaluate(Irq::PREAMBLE_DETECTED, 0).busy);
        g.on_irq(Irq::HEADER_VALID, 100);
        // Past the preamble grace but inside the payload bound: still busy.
        assert!(g.evaluate(Irq::empty(), 1000).busy);
    }

    #[test]
    fn quiet_status_forgets_stale_timestamps() {
        let mut g = gate();
        assert!(g.evaluate(Irq::PREAMBLE_DETECTED, 0).busy);
        assert!(!g.evaluate(Irq::empty(), 10).busy);
        // The earlier sighting must not shorten this one's grace.
        assert!(g.evaluate(Irq::PREAMBLE_DETECTED, 1000).busy);
        assert!(g.evaluate(Irq::PREAMBLE_DETECTED, 1163).busy);
    }

    #[test]
    fn reset_clears_everything() {
        let mut g = gate();
        g.on_irq(Irq::HEADER_VALID, 0);
        g.reset();
        assert!(!g.is_latched());
        assert!(!g.evaluate(Irq::empty(), 1).busy);
    }

    #[test]
    fn clock_wrap_is_handled() {
        let mut g = gate();
        g.on_irq(Irq::HEADER_VALID, u32::MAX - 10);
        assert_eq!(g.latched_busy(5), Some(true));
        assert_eq!(g.latched_busy(4000), None);
    }
}
