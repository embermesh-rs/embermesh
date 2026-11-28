//! The sensor's alert queue (upstream `SensorMesh::alertIf`, `Trigger`, `onAckRecv`).
//!
//! The queue only decides what is due; the handler sends. Two triggers exist (critical and low
//! battery) and at most [`MAX_CONCURRENT_ALERTS`] wait in the queue.

use heapless::Vec;
use meshcore::consts::MAX_PACKET_PAYLOAD;

use crate::roles::server::is_due;

/// Alerts waiting at once (`MAX_CONCURRENT_ALERTS`).
pub const MAX_CONCURRENT_ALERTS: usize = 4;
/// How long to wait for the ACK of an alert before the next attempt (`ALERT_ACK_EXPIRY_MILLIS`).
pub const ALERT_ACK_EXPIRY_MS: u32 = 8000;

/// Tries per contact before the alert moves on.
pub(crate) const MAX_ATTEMPTS: u8 = 4;

/// Slot of the critical-battery trigger.
pub(crate) const CRITICAL: usize = 0;
/// Slot of the low-battery trigger.
pub(crate) const LOW: usize = 1;
/// Number of triggers.
pub(crate) const TRIGGERS: usize = 2;

/// Who an alert goes to, and how hard it tries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AlertPriority {
    /// Contacts with `PERM_RECV_ALERTS_LO`, one attempt each.
    Low = 0,
    /// Contacts with `PERM_RECV_ALERTS_HI`, four attempts each.
    High = 1,
}

/// One alert condition (`Trigger`). It is armed while its text is set.
#[derive(Clone, Debug)]
pub struct Trigger {
    /// Unique timestamp of the current contact's message.
    pub(crate) timestamp: u32,
    /// The ACK each attempt expects.
    pub(crate) expected_acks: [u32; 4],
    pub(crate) pri: AlertPriority,
    /// The contact being served, -1 before the first.
    pub(crate) curr_contact_idx: i8,
    /// Attempts made on the current contact; [`MAX_ATTEMPTS`] means move on.
    pub(crate) attempt: u8,
    /// First attempt of the current contact (3 for a low alert, which tries once).
    first_attempt: u8,
    /// When the next attempt is due; `None` means now.
    pub(crate) send_expiry: Option<u32>,
    text: [u8; MAX_PACKET_PAYLOAD],
}

impl Trigger {
    /// A disarmed trigger of which every byte is zero.
    pub(crate) const fn blank() -> Self {
        Self {
            timestamp: 0,
            expected_acks: [0; 4],
            pri: AlertPriority::Low,
            curr_contact_idx: 0,
            attempt: 0,
            first_attempt: 0,
            send_expiry: None,
            text: [0; MAX_PACKET_PAYLOAD],
        }
    }

    /// Whether the condition is currently armed (`isTriggered`).
    pub fn is_triggered(&self) -> bool {
        self.text[0] != 0
    }

    /// The alert text.
    pub fn text(&self) -> &[u8] {
        let n = self
            .text
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.text.len());
        &self.text[..n]
    }
}

/// The two triggers and the queue of the armed ones.
#[derive(Clone, Debug)]
pub struct Alerts {
    triggers: [Trigger; TRIGGERS],
    queue: Vec<u8, MAX_CONCURRENT_ALERTS>,
}

impl Alerts {
    /// No alert armed; every byte zero.
    pub(crate) const fn blank() -> Self {
        Self {
            triggers: [Trigger::blank(), Trigger::blank()],
            queue: Vec::new(),
        }
    }

    /// The trigger in `slot` ([`CRITICAL`] or [`LOW`]).
    pub fn trigger(&self, slot: usize) -> &Trigger {
        &self.triggers[slot]
    }

    pub(crate) fn trigger_mut(&mut self, slot: usize) -> &mut Trigger {
        &mut self.triggers[slot]
    }

    /// Whether any alert waits to be sent.
    pub fn is_idle(&self) -> bool {
        self.queue.is_empty()
    }

    /// Alerts in the queue.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// The trigger slot at the head of the queue.
    pub(crate) fn head(&self) -> Option<usize> {
        self.queue.first().map(|&i| usize::from(i))
    }

    /// Removes the head of the queue.
    pub(crate) fn pop_head(&mut self) {
        if !self.queue.is_empty() {
            self.queue.remove(0);
        }
    }

    /// `alertIf`: arms the trigger when `condition` holds (if it is not armed and the queue has
    /// room), disarms it and takes it out of the queue when it does not.
    pub fn alert_if(&mut self, slot: usize, condition: bool, pri: AlertPriority, text: &str) {
        if condition {
            if !self.triggers[slot].is_triggered() && self.queue.len() < MAX_CONCURRENT_ALERTS {
                let t = &mut self.triggers[slot];
                t.text = [0; MAX_PACKET_PAYLOAD];
                // One byte stays zero as the terminator.
                let n = text.len().min(MAX_PACKET_PAYLOAD - 1);
                t.text[..n].copy_from_slice(&text.as_bytes()[..n]);
                t.pri = pri;
                t.send_expiry = None; // the first send is due now
                t.attempt = MAX_ATTEMPTS;
                t.first_attempt = 0;
                t.curr_contact_idx = -1;
                // Cannot fail: the length was checked above.
                let _ = self.queue.push(slot as u8);
            }
        } else if self.triggers[slot].is_triggered() {
            self.triggers[slot].text[0] = 0;
            if let Some(i) = self.queue.iter().position(|&q| usize::from(q) == slot) {
                self.queue.remove(i);
            }
        }
    }

    /// Starts the head alert on its next contact: the attempts restart (a low alert tries
    /// once) and `timestamp` is that contact's message time.
    pub(crate) fn begin_contact(&mut self, slot: usize, timestamp: u32) {
        let t = &mut self.triggers[slot];
        t.first_attempt = if t.pri == AlertPriority::Low { 3 } else { 0 };
        t.attempt = t.first_attempt;
        t.timestamp = timestamp;
    }

    /// Records that the head alert was sent (`attempt` counts it, the ACK is expected, the
    /// next attempt is due after [`ALERT_ACK_EXPIRY_MS`]).
    pub(crate) fn sent(&mut self, slot: usize, expected_ack: u32, now_ms: u32) {
        let t = &mut self.triggers[slot];
        if let Some(a) = t.expected_acks.get_mut(usize::from(t.attempt)) {
            *a = expected_ack;
        }
        t.attempt = t.attempt.saturating_add(1);
        t.send_expiry = Some(now_ms.wrapping_add(ALERT_ACK_EXPIRY_MS));
    }

    /// `onAckRecv`: whether `ack` answers an attempt on the head alert; if so the alert moves
    /// on to its next contact.
    pub(crate) fn on_ack(&mut self, ack: u32) -> bool {
        let Some(slot) = self.head() else {
            return false;
        };
        let t = &mut self.triggers[slot];
        let from = usize::from(t.first_attempt);
        let to = usize::from(t.attempt).min(t.expected_acks.len());
        if t.expected_acks
            .get(from..to)
            .is_some_and(|a| a.contains(&ack))
        {
            t.attempt = MAX_ATTEMPTS;
            t.send_expiry = None;
            return true;
        }
        false
    }

    /// When the head alert needs service: `Some(None)` now, `Some(Some(t))` at `t`, `None` if
    /// the queue is empty.
    pub(crate) fn due_at(&self) -> Option<Option<u32>> {
        self.head().map(|s| self.triggers[s].send_expiry)
    }

    /// Whether the head alert needs service at `now_ms`.
    pub(crate) fn head_is_due(&self, now_ms: u32) -> bool {
        self.due_at()
            .is_some_and(|d| d.is_none_or(|t| is_due(now_ms, t)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arms_once_and_disarms() {
        let mut a = Alerts::blank();
        a.alert_if(CRITICAL, true, AlertPriority::High, "Battery is critical!");
        a.alert_if(CRITICAL, true, AlertPriority::High, "again");
        assert_eq!(a.queued(), 1);
        let t = a.trigger(CRITICAL);
        assert!(t.is_triggered());
        assert_eq!(t.text(), b"Battery is critical!", "the first text stays");
        assert_eq!((t.attempt, t.curr_contact_idx), (4, -1));
        assert!(a.head_is_due(0));
        a.alert_if(LOW, true, AlertPriority::Low, "Battery is low");
        assert_eq!(a.queued(), 2);
        // Clearing the head keeps the other.
        a.alert_if(CRITICAL, false, AlertPriority::High, "");
        assert!(!a.trigger(CRITICAL).is_triggered());
        assert_eq!((a.queued(), a.head()), (1, Some(LOW)));
        // Clearing an unarmed trigger is harmless.
        a.alert_if(CRITICAL, false, AlertPriority::High, "");
        assert_eq!(a.queued(), 1);
        a.alert_if(LOW, false, AlertPriority::Low, "");
        assert!(a.is_idle());
    }

    #[test]
    fn a_full_queue_refuses_new_alerts() {
        let mut a = Alerts::blank();
        a.queue.extend_from_slice(&[0, 0, 0, 0]).unwrap();
        a.alert_if(LOW, true, AlertPriority::Low, "x");
        assert!(!a.trigger(LOW).is_triggered());
        assert_eq!(a.queued(), MAX_CONCURRENT_ALERTS);
    }

    #[test]
    fn long_text_is_cut_and_terminated() {
        let mut a = Alerts::blank();
        let long = "x".repeat(400);
        a.alert_if(LOW, true, AlertPriority::Low, &long);
        assert_eq!(a.trigger(LOW).text().len(), MAX_PACKET_PAYLOAD - 1);
    }

    #[test]
    fn high_tries_four_times_and_low_once() {
        let mut a = Alerts::blank();
        a.alert_if(CRITICAL, true, AlertPriority::High, "c");
        a.begin_contact(CRITICAL, 7);
        assert_eq!(a.trigger(CRITICAL).attempt, 0);
        for k in 0..4u32 {
            a.sent(CRITICAL, 100 + k, 1000 * k);
        }
        let t = a.trigger(CRITICAL);
        assert_eq!(t.attempt, MAX_ATTEMPTS);
        assert_eq!(t.expected_acks, [100, 101, 102, 103]);
        assert_eq!(t.send_expiry, Some(3000 + ALERT_ACK_EXPIRY_MS));

        let mut a = Alerts::blank();
        a.alert_if(LOW, true, AlertPriority::Low, "l");
        a.begin_contact(LOW, 7);
        assert_eq!(a.trigger(LOW).attempt, 3);
        a.sent(LOW, 55, 0);
        let t = a.trigger(LOW);
        assert_eq!((t.attempt, t.expected_acks[3]), (MAX_ATTEMPTS, 55));
    }

    #[test]
    fn ack_matches_a_sent_attempt_only() {
        let mut a = Alerts::blank();
        assert!(!a.on_ack(5), "empty queue");
        a.alert_if(CRITICAL, true, AlertPriority::High, "c");
        a.begin_contact(CRITICAL, 7);
        a.sent(CRITICAL, 100, 0);
        a.sent(CRITICAL, 101, 0);
        assert!(!a.on_ack(102), "not sent yet");
        assert!(!a.on_ack(0), "an unused slot is not an ACK");
        assert!(a.on_ack(100));
        let t = a.trigger(CRITICAL);
        assert_eq!((t.attempt, t.send_expiry), (MAX_ATTEMPTS, None));
    }

    #[test]
    fn a_low_alert_ignores_stale_acks_of_the_earlier_slots() {
        let mut a = Alerts::blank();
        a.alert_if(LOW, true, AlertPriority::Low, "l");
        a.trigger_mut(LOW).expected_acks = [9, 9, 9, 0];
        a.begin_contact(LOW, 1);
        a.sent(LOW, 77, 0);
        assert!(!a.on_ack(9));
        assert!(a.on_ack(77));
    }

    #[test]
    fn due_follows_the_expiry_across_the_wrap() {
        let mut a = Alerts::blank();
        assert_eq!(a.due_at(), None);
        a.alert_if(LOW, true, AlertPriority::Low, "l");
        assert!(
            a.head_is_due(u32::MAX),
            "send_expiry None is due at any uptime"
        );
        a.begin_contact(LOW, 1);
        a.sent(LOW, 1, u32::MAX - 100);
        assert!(!a.head_is_due(u32::MAX));
        assert!(a.head_is_due(ALERT_ACK_EXPIRY_MS - 101));
    }
}
