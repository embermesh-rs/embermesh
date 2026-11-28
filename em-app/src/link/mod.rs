//! Companion links: USB serial, BLE, and their fan-out (P4-DESIGN section 6).

#[cfg(feature = "serial")]
pub mod serial;
pub mod usb;
pub mod usb_demux;

use embermesh::link::{CompanionLink, Frame, LinkBusy, LinkEvent};

#[cfg(feature = "serial")]
pub use serial::serial_run;
#[cfg(feature = "usb")]
pub use usb::usb_run;
pub use usb::{USB, UsbCfg, UsbConsole, UsbLink, UsbShared, UsbSink, log_routed};
pub use usb_demux::{DemuxSink, UsbDemux, UsbMode};

/// Fans one companion out to two links (`MultiSerialInterface` semantics): connected if either
/// is; busy if any connected link is busy; a send goes to every connected link or to none; receive
/// alternates; the aggregate event is `Connected` on 0 to 1 links and `Disconnected` on 1 to 0.
#[derive(Debug)]
pub struct MultiLink<A: CompanionLink, B: CompanionLink> {
    /// The first link.
    pub a: A,
    /// The second link.
    pub b: B,
    /// The aggregate state last reported by [`CompanionLink::take_event`].
    up: bool,
    /// The next receive tries `b` first.
    b_first: bool,
}

impl<A: CompanionLink, B: CompanionLink> MultiLink<A, B> {
    /// A fan-out over `a` and `b`.
    pub const fn new(a: A, b: B) -> Self {
        Self {
            a,
            b,
            up: false,
            b_first: false,
        }
    }
}

impl<A: CompanionLink, B: CompanionLink> CompanionLink for MultiLink<A, B> {
    fn is_connected(&self) -> bool {
        self.a.is_connected() || self.b.is_connected()
    }

    /// Only a connected link can be busy (a link that is not connected is not asked).
    fn is_write_busy(&self) -> bool {
        (self.a.is_connected() && self.a.is_write_busy())
            || (self.b.is_connected() && self.b.is_write_busy())
    }

    /// Sends to every connected link, or to none when one of them is busy (so a retry never
    /// duplicates a frame on the other link). `Ok` when nobody is connected.
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        let a = self.a.is_connected();
        let b = self.b.is_connected();
        if (a && self.a.is_write_busy()) || (b && self.b.is_write_busy()) {
            return Err(LinkBusy);
        }
        // The first link decides: if it refuses, nothing was sent. The second then cannot
        // refuse after its own busy check; if it does, the frame is lost on that link only and
        // never repeated on the first.
        if a {
            self.a.try_send(frame)?;
            if b {
                let _ = self.b.try_send(frame);
            }
            Ok(())
        } else if b {
            self.b.try_send(frame)
        } else {
            Ok(())
        }
    }

    /// Alternates between the links so neither starves the other.
    fn try_recv(&mut self) -> Option<Frame> {
        let first_b = self.b_first;
        let frame = if first_b {
            self.b.try_recv().or_else(|| self.a.try_recv())
        } else {
            self.a.try_recv().or_else(|| self.b.try_recv())
        };
        if frame.is_some() {
            self.b_first = !first_b;
        }
        frame
    }

    /// Drains the links' own events and reports only the aggregate edge.
    fn take_event(&mut self) -> Option<LinkEvent> {
        loop {
            let pulled = self.a.take_event().is_some() | self.b.take_event().is_some();
            let up = self.is_connected();
            if up != self.up {
                self.up = up;
                return Some(if up {
                    LinkEvent::Connected
                } else {
                    LinkEvent::Disconnected
                });
            }
            if !pulled {
                return None;
            }
        }
    }

    /// Both links hear it; each acts only if it has a connection that cares.
    fn sync_finished(&mut self) {
        self.a.sync_finished();
        self.b.sync_finished();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::vec::Vec;

    use super::*;

    #[derive(Default)]
    struct Fake {
        up: bool,
        busy: bool,
        refuse: bool,
        sent: Vec<Vec<u8>>,
        rx: VecDeque<Frame>,
        ev: VecDeque<LinkEvent>,
        synced: u32,
    }

    impl CompanionLink for Fake {
        fn is_connected(&self) -> bool {
            self.up
        }
        fn is_write_busy(&self) -> bool {
            self.busy
        }
        fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
            if self.refuse {
                return Err(LinkBusy);
            }
            self.sent.push(frame.to_vec());
            Ok(())
        }
        fn try_recv(&mut self) -> Option<Frame> {
            self.rx.pop_front()
        }
        fn take_event(&mut self) -> Option<LinkEvent> {
            self.ev.pop_front()
        }
        fn sync_finished(&mut self) {
            self.synced += 1;
        }
    }

    fn fr(b: u8) -> Frame {
        Frame::from_slice(&[b]).unwrap()
    }

    fn multi() -> MultiLink<Fake, Fake> {
        MultiLink::new(Fake::default(), Fake::default())
    }

    #[test]
    fn connected_if_either() {
        let mut m = multi();
        assert!(!m.is_connected());
        m.b.up = true;
        assert!(m.is_connected());
        m.b.up = false;
        m.a.up = true;
        assert!(m.is_connected());
    }

    #[test]
    fn busy_only_if_a_connected_link_is_busy() {
        let mut m = multi();
        m.a.busy = true;
        assert!(!m.is_write_busy());
        m.a.up = true;
        assert!(m.is_write_busy());
        m.a.busy = false;
        m.b.busy = true;
        assert!(!m.is_write_busy());
        m.b.up = true;
        assert!(m.is_write_busy());
    }

    #[test]
    fn send_with_nobody_connected_is_ok_and_sends_nothing() {
        let mut m = multi();
        assert_eq!(m.try_send(&[1]), Ok(()));
        assert!(m.a.sent.is_empty() && m.b.sent.is_empty());
    }

    #[test]
    fn send_goes_to_every_connected_link_only() {
        let mut m = multi();
        m.a.up = true;
        m.try_send(&[1]).unwrap();
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (1, 0));
        m.b.up = true;
        m.try_send(&[2]).unwrap();
        assert_eq!((m.a.sent.len(), m.b.sent.len()), (2, 1));
    }

    #[test]
    fn send_is_all_or_nothing_when_one_connected_link_is_busy() {
        let mut m = multi();
        m.a.up = true;
        m.b.up = true;
        m.b.busy = true;
        assert_eq!(m.try_send(&[1]), Err(LinkBusy));
        assert!(m.a.sent.is_empty() && m.b.sent.is_empty());
        // A busy link that is not connected does not block.
        m.b.up = false;
        assert_eq!(m.try_send(&[1]), Ok(()));
        assert_eq!(m.a.sent.len(), 1);
    }

    #[test]
    fn a_refusing_first_link_leaves_the_second_untouched() {
        let mut m = multi();
        m.a.up = true;
        m.b.up = true;
        m.a.refuse = true;
        assert_eq!(m.try_send(&[1]), Err(LinkBusy));
        assert!(m.b.sent.is_empty());
        // The second refusing after the first took it is not repeated on the first.
        m.a.refuse = false;
        m.b.refuse = true;
        assert_eq!(m.try_send(&[1]), Ok(()));
        assert_eq!(m.a.sent.len(), 1);
        // With only the second connected its refusal is reported.
        m.a.up = false;
        assert_eq!(m.try_send(&[1]), Err(LinkBusy));
    }

    #[test]
    fn receive_alternates_and_falls_back() {
        let mut m = multi();
        m.a.rx.extend([fr(1), fr(2), fr(3)]);
        m.b.rx.extend([fr(10), fr(11)]);
        let got: Vec<u8> = core::iter::from_fn(|| m.try_recv()).map(|f| f[0]).collect();
        assert_eq!(got, [1, 10, 2, 11, 3]);
        assert_eq!(m.try_recv(), None);
    }

    #[test]
    fn sync_finished_reaches_both_links() {
        let mut m = multi();
        m.sync_finished();
        assert_eq!((m.a.synced, m.b.synced), (1, 1));
    }

    #[test]
    fn events_are_aggregated_on_zero_to_one_and_one_to_zero() {
        let mut m = multi();
        assert_eq!(m.take_event(), None);
        m.a.up = true;
        m.a.ev.push_back(LinkEvent::Connected);
        assert_eq!(m.take_event(), Some(LinkEvent::Connected));
        assert_eq!(m.take_event(), None);
        // The second link joins: no new event.
        m.b.up = true;
        m.b.ev.push_back(LinkEvent::Connected);
        assert_eq!(m.take_event(), None);
        // One leaves: still up.
        m.a.up = false;
        m.a.ev.push_back(LinkEvent::Disconnected);
        assert_eq!(m.take_event(), None);
        // The last leaves.
        m.b.up = false;
        m.b.ev.push_back(LinkEvent::Disconnected);
        assert_eq!(m.take_event(), Some(LinkEvent::Disconnected));
        assert_eq!(m.take_event(), None);
    }

    #[test]
    fn text_session_events_without_a_connection_raise_nothing() {
        let mut m = multi();
        // A text session: the link raised an event but is not connected.
        m.a.ev
            .extend([LinkEvent::Connected, LinkEvent::Disconnected]);
        assert_eq!(m.take_event(), None);
        assert!(m.a.ev.is_empty());
    }
}
